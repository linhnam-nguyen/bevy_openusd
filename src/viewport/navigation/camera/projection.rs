//! Free-camera projection transitions. The authored camera is never a target.

use bevy::camera::{
    Camera, CameraProjection, OrthographicProjection, PerspectiveProjection, Projection,
    ScalingMode,
};
use bevy::camera_controller::pan_orbit_camera::controller::component::PanOrbitCamera;
use bevy::math::DVec3;
use bevy::prelude::*;
use usd_bevy::UsdCamera;
use viewport_protocol::{CameraProjectionMode, SessionId};

use super::framing::{orthographic_scale_bounds, validated_orthographic_projection};
use super::navigation::{adaptive_far, adaptive_near};
use super::{
    ArcballCamera, CameraNavigationConfig, MAX_CAMERA_DISTANCE, MIN_CAMERA_DISTANCE,
    effective_viewport_size, sync_pan_orbit_from_arcball,
};

pub(crate) type CameraViewQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Camera,
        &'static mut Transform,
        &'static mut ArcballCamera,
        &'static mut Projection,
        &'static mut PanOrbitCamera,
    ),
    (With<Camera3d>, Without<UsdCamera>),
>;

/// The perspective lens and suspended free view belong only to this renderer
/// session; mounting an authored camera cannot replace either.
#[derive(Resource, Default)]
pub(crate) struct CameraProjectionMemory {
    owner: Option<CameraScope>,
    controller: Option<SessionId>,
    perspective: Option<PerspectiveProjection>,
    suspended: Option<SuspendedView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CameraScope {
    pub(crate) entity: Entity,
    pub(crate) stage_generation: u64,
}

struct SuspendedView {
    projection: Projection,
    transform: Transform,
    rig: ArcballCamera,
}

pub(crate) fn projection_mode(projection: &Projection) -> Option<CameraProjectionMode> {
    match projection {
        Projection::Perspective(_) => Some(CameraProjectionMode::Perspective),
        Projection::Orthographic(_) => Some(CameraProjectionMode::Orthographic),
        Projection::Custom(_) => None,
    }
}

fn viewport_dimensions(viewport: Option<Vec2>) -> Result<Vec2, &'static str> {
    viewport
        .filter(|size| size.is_finite() && size.min_element() > 0.0)
        .ok_or("Camera viewport dimensions are unavailable")
}

fn half_fov_tangent(fov: f32) -> Option<f64> {
    let fov = f64::from(fov);
    if !(0.0..std::f64::consts::PI).contains(&fov) {
        return None;
    }
    let tangent = (fov * 0.5).tan();
    (tangent.is_finite() && tangent > 0.0).then_some(tangent)
}

/// Computes a ULP-aware precision tolerance for `f32` `Transform::translation`
/// quantization at large world offsets. Rejects poses whose `f32` ULP floor
/// exceeds 5% of pivot depth so collapsed or unrepresentable poses still fail.
fn ulp_aware_tolerance(focus: DVec3, translation: Vec3, distance: f64) -> Option<f64> {
    if !distance.is_finite() || distance <= 0.0 {
        return None;
    }
    let world_scale = focus
        .abs()
        .max_element()
        .max(f64::from(translation.abs().max_element()))
        .max(1.0);
    let scale_f32 = world_scale as f32;
    if !scale_f32.is_finite() {
        return None;
    }
    let f32_ulp = f64::from(scale_f32.next_up() - scale_f32).max(f64::from(f32::EPSILON));
    let ulp_floor = f32_ulp * 8.0;
    if ulp_floor > distance * 0.05 {
        return None;
    }
    Some((distance * 1.0e-4).max(ulp_floor))
}

/// Use represented pose and positive forward depth, not the length of an
/// arbitrary camera-to-object vector. Reject an unrepresentable pivot instead
/// of silently switching to a different framing.
fn pivot_depth(rig: &ArcballCamera, transform: &Transform) -> Option<f64> {
    let focus = rig.focus_dvec3();
    if !focus.is_finite()
        || !transform.translation.is_finite()
        || !transform.rotation.is_finite()
        || !transform.rotation.is_normalized()
    {
        return None;
    }
    let forward = (transform.rotation * Vec3::NEG_Z).as_dvec3();
    let offset = focus - transform.translation.as_dvec3();
    let depth = offset.dot(forward);
    if !(MIN_CAMERA_DISTANCE..=MAX_CAMERA_DISTANCE).contains(&depth) {
        return None;
    }
    let tolerance = ulp_aware_tolerance(focus, transform.translation, depth)?;
    let lateral = (offset - forward * depth).length();
    (lateral <= tolerance).then_some(depth)
}

fn orthographic_height(ortho: &OrthographicProjection, viewport: Vec2) -> Option<f64> {
    // Update from the actual scaling mode/viewport, not the scalar alone.
    let candidate =
        validated_orthographic_projection(f64::from(ortho.scale), ortho, Some(viewport))?;
    let height = f64::from(candidate.area.height());
    (height.is_finite() && height > 0.0).then_some(height)
}

fn finite_matrix(projection: &Projection) -> bool {
    projection
        .get_clip_from_view()
        .to_cols_array()
        .iter()
        .all(|value| value.is_finite())
}

fn switch_candidate(
    projection: &Projection,
    rig: &ArcballCamera,
    transform: &Transform,
    viewport: Vec2,
    memory: &CameraProjectionMemory,
    config: &CameraNavigationConfig,
) -> Result<(Projection, ArcballCamera, Transform), &'static str> {
    let depth = pivot_depth(rig, transform).ok_or("Free-camera pivot is not representable")?;
    let mut next_rig = rig.clone();
    let mut next_transform = *transform;
    let next = match projection {
        Projection::Perspective(lens) => {
            let tangent = half_fov_tangent(lens.fov).ok_or("Invalid perspective field of view")?;
            if !lens.near.is_finite() || lens.near <= 0.0 || depth <= f64::from(lens.near) {
                return Err("Pivot is outside the perspective near plane");
            }
            let height = 2.0 * depth * tangent;
            let ortho = OrthographicProjection {
                near: 0.0,
                far: adaptive_far(depth, depth, config.empty_scene_radius, 0.0, config),
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: 1.0,
                },
                ..OrthographicProjection::default_3d()
            };
            let (min, max) = orthographic_scale_bounds(&ortho, Some(viewport))
                .ok_or("Orthographic viewport is not representable")?;
            // Reject rather than accept a visible framing jump at the bounds.
            if !(min..=max).contains(&height) {
                return Err("Orthographic framing exceeds navigation bounds");
            }
            let ortho = validated_orthographic_projection(height, &ortho, Some(viewport))
                .ok_or("Orthographic framing is not representable")?;
            next_rig.distance = depth as f32;
            next_rig.zoom_target = depth;
            Projection::Orthographic(ortho)
        }
        Projection::Orthographic(ortho) => {
            if ortho.viewport_origin != Vec2::splat(0.5) {
                return Err(
                    "An off-center orthographic projection cannot preserve the free-camera pivot",
                );
            }
            let height =
                orthographic_height(ortho, viewport).ok_or("Invalid orthographic framing")?;
            let mut lens = memory.perspective.clone().unwrap_or_default();
            let tangent = half_fov_tangent(lens.fov).ok_or("Invalid perspective field of view")?;
            let distance = height / (2.0 * tangent);
            if !(MIN_CAMERA_DISTANCE..=MAX_CAMERA_DISTANCE).contains(&distance) {
                return Err("Perspective framing exceeds navigation bounds");
            }
            let forward = (transform.rotation * Vec3::NEG_Z).as_dvec3();
            let focus = rig.focus_dvec3();
            next_transform.translation = (focus - forward * distance).as_vec3();
            let represented_depth =
                pivot_depth(rig, &next_transform).ok_or("Perspective pose is not representable")?;
            let depth_tol = ulp_aware_tolerance(focus, next_transform.translation, distance)
                .ok_or("Perspective framing loses precision at this world offset")?;
            if (represented_depth - distance).abs() > depth_tol {
                return Err("Perspective framing loses precision at this world offset");
            }
            lens.near = adaptive_near(represented_depth, config);
            lens.far = adaptive_far(
                represented_depth,
                represented_depth,
                config.empty_scene_radius,
                lens.near,
                config,
            );
            if represented_depth <= f64::from(lens.near) {
                return Err("Perspective pivot would be clipped");
            }
            lens.update(viewport.x, viewport.y);
            next_rig.distance = represented_depth as f32;
            next_rig.zoom_target = represented_depth;
            Projection::Perspective(lens)
        }
        Projection::Custom(_) => return Err("Unsupported camera projection"),
    };
    if !finite_matrix(&next) {
        return Err("Camera projection matrix is not finite");
    }
    Ok((next, next_rig, next_transform))
}

impl CameraProjectionMemory {
    pub(crate) fn owns(&self, scope: CameraScope) -> bool {
        self.owner == Some(scope)
    }

    pub(crate) fn bind_scope(&mut self, scope: CameraScope) {
        if !self.owns(scope) {
            let same_camera = self.owner.is_some_and(|owner| owner.entity == scope.entity);
            if same_camera {
                self.retire_suspended_view();
            } else {
                self.retire();
            }
            self.owner = Some(scope);
        }
    }

    /// Session replacement cannot inherit a suspended pose. A first
    /// subscription with no camera state is harmless.
    pub(crate) fn bind_controller(&mut self, controller: Option<&SessionId>) -> bool {
        let changed = self.controller.as_ref() != controller;
        let retire_mount = changed && self.suspended.is_some();
        if changed {
            if retire_mount {
                self.retire();
            }
            self.controller = controller.cloned();
        }
        retire_mount
    }

    pub(crate) fn has_suspended_view(&self) -> bool {
        self.suspended.is_some()
    }

    /// Stage replacement retires a suspended authored-camera transition, not
    /// the free lens of a still-live camera entity.
    pub(crate) fn retire_suspended_view(&mut self) {
        self.suspended = None;
    }

    /// Camera recreation or an explicit default-rig fallback retires both.
    pub(crate) fn retire(&mut self) {
        self.owner = None;
        self.perspective = None;
        self.retire_suspended_view();
    }

    /// A successful switch is one camera transaction; no state changes on failure.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn switch(
        &mut self,
        camera: &Camera,
        rig: &mut ArcballCamera,
        transform: &mut Transform,
        projection: &mut Projection,
        pan_orbit: &mut PanOrbitCamera,
        expected: CameraProjectionMode,
        requested: CameraProjectionMode,
        config: &CameraNavigationConfig,
    ) -> Result<(), &'static str> {
        if !camera.is_active {
            return Err("Viewport camera is inactive");
        }
        if projection_mode(projection) != Some(expected) {
            return Err("Stale or unsupported camera projection");
        }
        if expected == requested {
            return Ok(());
        }
        let viewport = viewport_dimensions(effective_viewport_size(Some(camera)))?;
        let (next, next_rig, next_transform) =
            switch_candidate(projection, rig, transform, viewport, self, config)?;
        if let Projection::Perspective(lens) = projection {
            self.perspective = Some(lens.clone());
        }
        *projection = next;
        *rig = next_rig;
        *transform = next_transform;
        sync_pan_orbit_from_arcball(rig, pan_orbit);
        Ok(())
    }

    pub(crate) fn suspend(
        &mut self,
        scope: CameraScope,
        projection: &Projection,
        transform: &Transform,
        rig: &ArcballCamera,
    ) -> Result<(), &'static str> {
        if projection_mode(projection).is_none()
            || !finite_matrix(projection)
            || pivot_depth(rig, transform).is_none()
        {
            return Err("The free-camera rig is not representable");
        }
        self.bind_scope(scope);
        self.suspended = Some(SuspendedView {
            projection: projection.clone(),
            transform: *transform,
            rig: rig.clone(),
        });
        Ok(())
    }

    pub(crate) fn restore(
        &mut self,
        scope: CameraScope,
        camera: &Camera,
        rig: &mut ArcballCamera,
        transform: &mut Transform,
        projection: &mut Projection,
        pan_orbit: &mut PanOrbitCamera,
    ) -> Result<(), &'static str> {
        if !self.owns(scope) {
            return Err("Suspended free-camera scope is obsolete");
        }
        let saved = self
            .suspended
            .as_ref()
            .ok_or("No suspended free-camera view")?;
        let viewport = viewport_dimensions(effective_viewport_size(Some(camera)))?;
        let mut next = saved.projection.clone();
        match &mut next {
            Projection::Perspective(lens) => lens.update(viewport.x, viewport.y),
            Projection::Orthographic(ortho) => {
                *ortho = validated_orthographic_projection(
                    f64::from(ortho.scale),
                    ortho,
                    Some(viewport),
                )
                .ok_or("Suspended orthographic framing is invalid at this viewport size")?;
            }
            Projection::Custom(_) => return Err("Suspended camera projection is unsupported"),
        }
        if !finite_matrix(&next) || pivot_depth(&saved.rig, &saved.transform).is_none() {
            return Err("Suspended camera view is invalid");
        }
        *projection = next;
        *transform = saved.transform;
        *rig = saved.rig.clone();
        self.suspended = None;
        sync_pan_orbit_from_arcball(rig, pan_orbit);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/camera/projection_tests.rs"]
mod tests;
