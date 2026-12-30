//! Independent viewer-local crop. Reuses the existing oriented-box manipulation pose.
use super::{SectionBoxClipPlanes, SectionBoxPoseAuthority, SectionBoxState};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SceneExtent, SceneFramingGeometry};
use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use viewport_protocol::SceneAnchor;
use viewport_protocol::viewport::interaction::{CropBoxPose, CropViewState, MIN_CROP_HALF_EXTENT};

#[derive(Resource, Default)]
pub(crate) struct ViewportCrop {
    pub(crate) box_pose: SectionBoxState,
    stage_generation: Option<u64>,
}

impl ViewportCrop {
    pub(crate) fn enabled(&self) -> bool {
        self.box_pose.enabled && self.box_pose.visible
    }
    pub(crate) fn read_model(&self) -> CropViewState {
        let transform = self.box_pose.transform;
        let pose = self.enabled().then(|| CropBoxPose {
            center: transform.translation.to_array(),
            half_extents: (transform.scale * 0.5).to_array(),
            rotation_xyzw: transform.rotation.to_array(),
        });
        CropViewState {
            pose,
            section_caps_supported: false,
            surface_clipping_active: pose.is_some(),
            unsupported_surface_count: 0,
            uncapped_surface_count: 0,
        }
    }
    pub(crate) fn clear(&mut self) {
        if !self.enabled() {
            return;
        }
        let next = self.box_pose.revision.saturating_add(1);
        let context = self.box_pose.bounds_context_generation.saturating_add(1);
        self.box_pose = SectionBoxState::default();
        self.box_pose.revision = next;
        self.box_pose.bounds_context_generation = context;
        self.stage_generation = None;
    }
    pub(crate) fn retire_unless(&mut self, stage: Option<u64>) {
        if self.stage_generation != stage {
            self.clear();
        }
    }
    /// Shared renderer-neutral viewpoint restore seam, also used by initial fit.
    pub(crate) fn restore(
        &mut self,
        generation: u64,
        pose: CropBoxPose,
    ) -> Result<(), &'static str> {
        if generation == 0 {
            return Err("Crop requires a live stage");
        }
        let pose = pose.validated().ok_or("Invalid crop viewpoint")?;
        let transform = Transform {
            translation: Vec3::from_array(pose.center),
            rotation: Quat::from_array(pose.rotation_xyzw),
            scale: Vec3::from_array(pose.half_extents) * 2.0,
        };
        if !transform.to_matrix().inverse().is_finite() {
            return Err("Crop transform is not invertible");
        }
        self.box_pose.enabled = true;
        self.box_pose.visible = true;
        self.box_pose.transform = transform;
        self.box_pose.clip_planes = SectionBoxClipPlanes::from_transform(transform);
        self.box_pose.pose_authority = SectionBoxPoseAuthority::UserAdjusted;
        self.box_pose.face_drag = None;
        self.box_pose.revision = self.box_pose.revision.saturating_add(1);
        self.box_pose.bounds_context_generation =
            self.box_pose.bounds_context_generation.saturating_add(1);
        self.stage_generation = Some(generation);
        Ok(())
    }
    pub(crate) fn fit(
        &mut self,
        generation: u64,
        min: Vec3,
        max: Vec3,
    ) -> Result<(), &'static str> {
        if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
            return Err("No finite crop bounds");
        }
        let (center, half) =
            super::pose::fitted_box_center_and_half_extents(min, max, MIN_CROP_HALF_EXTENT);
        self.restore(
            generation,
            CropBoxPose {
                center: center.to_array(),
                half_extents: half.to_array(),
                rotation_xyzw: Quat::IDENTITY.to_array(),
            },
        )
    }
}

pub(crate) fn valid_transform(transform: Transform) -> bool {
    CropBoxPose {
        center: transform.translation.to_array(),
        half_extents: (transform.scale * 0.5).to_array(),
        rotation_xyzw: transform.rotation.to_array(),
    }
    .validated()
    .is_some()
        && transform.to_matrix().inverse().is_finite()
}

#[derive(SystemParam)]
pub(crate) struct CropFitSources<'w, 's> {
    extent: Option<Res<'w, SceneExtent>>,
    framing_geometry: Option<Res<'w, SceneFramingGeometry>>,
    cameras: Query<'w, 's, &'static Camera, With<Camera3d>>,
    projected:
        Option<Res<'w, crate::viewport::navigation::selection::SelectedRenderableProjection>>,
    contextual_renderables: Query<'w, 's, super::bounds::ContextualRenderableItem<'static>>,
}
impl CropFitSources<'_, '_> {
    pub(crate) fn contextual_bounds(
        &self,
        targets: &[SceneAnchor],
        index: &SceneAnchorIndex,
    ) -> Option<(Vec3, Vec3)> {
        if self
            .cameras
            .iter()
            .filter(|camera| camera.is_active)
            .count()
            != 1
        {
            return None;
        }
        super::bounds::contextual_bounds(targets, index, &self.contextual_renderables)
            .map(|bounds| (bounds.min, bounds.max))
    }

    pub(crate) fn scene_ready(&self, index: &SceneAnchorIndex, selection_revision: u64) -> bool {
        self.bounds(None, index, selection_revision)
            .is_some_and(|(min, max)| min.is_finite() && max.is_finite() && min.cmple(max).all())
    }

    pub(crate) fn selection_ready(
        &self,
        targets: &[SceneAnchor],
        index: &SceneAnchorIndex,
        selection_revision: u64,
    ) -> bool {
        !targets.is_empty()
            && self
                .bounds(Some(targets), index, selection_revision)
                .is_some_and(|(min, max)| {
                    min.is_finite() && max.is_finite() && min.cmple(max).all()
                })
    }

    pub(crate) fn scene_framing_sources(
        &self,
    ) -> Option<(&SceneExtent, Option<&SceneFramingGeometry>)> {
        if self
            .cameras
            .iter()
            .filter(|camera| camera.is_active)
            .count()
            != 1
        {
            return None;
        }
        let extent = self.extent.as_deref()?;
        extent.visible_geometry_bounds()?;
        Some((extent, self.framing_geometry.as_deref()))
    }

    pub(crate) fn bounds(
        &self,
        selection: Option<&[SceneAnchor]>,
        index: &SceneAnchorIndex,
        selection_revision: u64,
    ) -> Option<(Vec3, Vec3)> {
        if self
            .cameras
            .iter()
            .filter(|camera| camera.is_active)
            .count()
            != 1
        {
            return None;
        }
        match selection {
            Some(targets) => self
                .projected
                .as_ref()?
                .crop_fit_bounds(
                    selection_revision,
                    (index.revision(), index.resident_binding_revision()),
                    targets.len(),
                )
                .map(|bounds| (bounds.min, bounds.max)),
            None => self
                .extent
                .as_ref()
                .and_then(|extent| extent.visible_geometry_bounds()),
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/section_box/crop_tests.rs"]
mod tests;
