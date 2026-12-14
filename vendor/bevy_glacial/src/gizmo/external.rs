//! Host-admitted ordered samples, using the same Gizmo core and draw storage.

use super::*;
use bevy::ecs::system::SystemParam;
use mouse_interact::ExternalGizmoInput;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExternalGizmoPhase {
    Press,
    Drag,
    Release,
}

/// The host executes a sample and captures the resulting transform before it
/// releases ownership. Last still owns drawing and storage cleanup.
#[derive(SystemParam)]
pub struct ExternalGizmoDriver<'w> {
    options: Option<Res<'w, GizmoOptions>>,
    storage: Option<ResMut<'w, GizmoStorage>>,
    input: Option<ResMut<'w, ExternalGizmoInput>>,
}

pub(super) fn view_config(
    camera: &Camera,
    camera_transform: &GlobalTransform,
    viewport: bevy::math::Rect,
    scale_factor: f32,
    options: &GizmoOptions,
) -> GizmoConfig {
    let mut visuals = options.visuals;
    let mut logical_pixel_ratio = 1.0;
    if let Some(size) = options.screen_size {
        logical_pixel_ratio = viewport.height() / size.content_css_height;
        if !logical_pixel_ratio.is_finite() || logical_pixel_ratio <= 0.0 {
            logical_pixel_ratio = 0.0;
        }
        visuals.gizmo_size = size.target_css_pixels * logical_pixel_ratio;
        visuals.stroke_width *= logical_pixel_ratio;
    }
    let viewport = Rect::from_min_max(
        Pos2::new(viewport.min.x, viewport.min.y),
        Pos2::new(viewport.max.x, viewport.max.y),
    );
    let divisor = if options.accurate_mode { 2.0 } else { 1.0 };
    GizmoConfig {
        view_matrix: camera_transform.to_matrix().inverse().as_dmat4().into(),
        projection_matrix: camera.clip_from_view().as_dmat4().into(),
        viewport,
        modes: options.gizmo_modes,
        mode_override: options.mode_override,
        orientation: options.gizmo_orientation,
        pivot_point: options.pivot_point,
        visuals,
        gizmo_size_scale: options.gizmo_size_scale,
        screen_space_handles: options.screen_size.is_some(),
        logical_pixel_ratio,
        snapping: options.snapping,
        snap_angle: options.snap_angle / divisor,
        snap_distance: options.snap_distance / divisor,
        snap_scale: options.snap_scale / divisor,
        pixels_per_point: scale_factor,
        bounds_faces: false,
        bounds_min_thickness: core::DEFAULT_BOUNDS_MIN_THICKNESS,
    }
}

impl ExternalGizmoDriver<'_> {
    /// Classify a deferred press using the exact same core, configuration,
    /// retained bounds baseline and fresh-press transitions as `sample`.
    /// The cloned core is discarded: no drag, target, draw map or sampled
    /// flag can be changed by classification of a later FIFO transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn probe_press(
        &self,
        position: Vec2,
        camera: &Camera,
        camera_transform: &GlobalTransform,
        scale_factor: f32,
        entity: Entity,
        transform: &Transform,
        bounds: Option<&BoundsGizmoTarget>,
    ) -> Option<bool> {
        let options = self.options.as_deref()?;
        let storage = self.storage.as_deref()?;
        self.input.as_deref()?;
        let viewport = camera.logical_viewport_rect()?;
        if !camera.is_active
            || !position.is_finite()
            || !viewport.size().is_finite()
            || viewport.size().min_element() <= 0.0
            || !scale_factor.is_finite()
            || scale_factor <= 0.0
        {
            return None;
        }
        let mut config = view_config(camera, camera_transform, viewport, scale_factor, options);
        config.mode_override = None;
        config.bounds_faces = bounds.is_some();
        let uuid = if options.group_targets {
            Some(GIZMO_GROUP_UUID)
        } else {
            storage
                .entity_gizmo_map
                .get(&entity)
                .copied()
                .filter(|id| *id != GIZMO_GROUP_UUID)
        };
        let mut gizmo = uuid
            .and_then(|id| storage.gizmos.get(&id))
            .cloned()
            .unwrap_or_default();
        gizmo.update_config(config);
        gizmo.update_bounds_face_handle_generation(
            bounds.map_or(0, BoundsGizmoTarget::baseline_generation),
        );
        let targets = [math::Transform {
            translation: transform.translation.as_dvec3().into(),
            rotation: transform.rotation.as_dquat().into(),
            scale: transform.scale.as_dvec3().into(),
        }];
        let cursor_pos = (position.x, position.y);
        let _ = gizmo.update(
            GizmoInteraction {
                cursor_pos,
                hovered: false,
                drag_started: false,
                dragging: false,
            },
            &targets,
        );
        let _ = gizmo.update(
            GizmoInteraction {
                cursor_pos,
                hovered: true,
                drag_started: true,
                dragging: true,
            },
            &targets,
        );
        Some(gizmo.is_focused())
    }

    /// None means no qualified renderer context. Some(false) is a geometric
    /// miss on Press, not a prior-frame focus result. Positions are already in
    /// camera logical pixels, so no Window/egui hover-map re-hit is needed.
    #[allow(clippy::too_many_arguments)]
    pub fn sample(
        &mut self,
        phase: ExternalGizmoPhase,
        position: Vec2,
        camera: &Camera,
        camera_transform: &GlobalTransform,
        scale_factor: f32,
        entity: Entity,
        transform: &mut Transform,
        target: &mut GizmoTarget,
        bounds: Option<&BoundsGizmoTarget>,
    ) -> Option<bool> {
        let options = self.options.as_deref()?;
        let storage = self.storage.as_deref_mut()?;
        let input = self.input.as_deref_mut()?;
        let viewport = camera.logical_viewport_rect()?;
        if !camera.is_active
            || !position.is_finite()
            || !viewport.size().is_finite()
            || viewport.size().min_element() <= 0.0
            || !scale_factor.is_finite()
            || scale_factor <= 0.0
        {
            return None;
        }
        let mut config = view_config(camera, camera_transform, viewport, scale_factor, options);
        config.mode_override = None;
        config.bounds_faces = bounds.is_some();
        let uuid = if options.group_targets {
            GIZMO_GROUP_UUID
        } else {
            storage
                .entity_gizmo_map
                .get(&entity)
                .copied()
                .filter(|id| *id != GIZMO_GROUP_UUID)
                .unwrap_or_else(Uuid::new_v4)
        };
        storage.entity_gizmo_map.insert(entity, uuid);
        if !storage.target_entities.contains(&entity) {
            storage.target_entities.push(entity);
        }
        let gizmo = storage.gizmos.entry(uuid).or_default();
        gizmo.update_config(config);
        gizmo.update_bounds_face_handle_generation(
            bounds.map_or(0, BoundsGizmoTarget::baseline_generation),
        );
        let to_core = |transform: &Transform| math::Transform {
            translation: transform.translation.as_dvec3().into(),
            rotation: transform.rotation.as_dquat().into(),
            scale: transform.scale.as_dvec3().into(),
        };
        let cursor_pos = (position.x, position.y);
        // Clear any retired subgizmo before a fresh press without replacing
        // the retained bounds-face geometry/baseline or inventing a picker.
        if phase == ExternalGizmoPhase::Press {
            let _ = gizmo.update(
                GizmoInteraction {
                    cursor_pos,
                    hovered: false,
                    drag_started: false,
                    dragging: false,
                },
                &[to_core(transform)],
            );
        }
        let result = gizmo.update(
            GizmoInteraction {
                cursor_pos,
                hovered: true,
                drag_started: phase == ExternalGizmoPhase::Press,
                dragging: true,
            },
            &[to_core(transform)],
        );
        let hit = gizmo.is_focused();
        target.is_focused = hit;
        target.is_active = result.is_some();
        target.latest_result = result.as_ref().map(|(result, _)| *result);
        if let Some((result, transforms)) = result {
            if let Some(updated) = transforms.first() {
                apply_result_transform(transform, result, *updated);
            }
        }
        // The release position is consumed above while the subgizmo is still
        // active. End its core drag only afterwards; keep the captured result
        // available to the host until it has copied the pose.
        if phase == ExternalGizmoPhase::Release {
            let _ = gizmo.update(
                GizmoInteraction {
                    cursor_pos,
                    hovered: false,
                    drag_started: false,
                    dragging: false,
                },
                &[to_core(transform)],
            );
        }
        input.sampled = phase != ExternalGizmoPhase::Release;
        Some(hit)
    }
}
