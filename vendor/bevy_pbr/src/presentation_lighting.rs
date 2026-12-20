//! Presentation-only lighting policy for a qualified single camera.
//!
//! The application owns the key light and requested scope. The render world
//! uses the same positive scope for direct lights and environment uniforms.
use bevy_ecs::prelude::*;
use bevy_render::Extract;

/// The key is an ordinary directional light with normal shadow cascades.
/// Keep its identity even when the scope is inactive so stale extraction
/// cannot expose the key as an authored scene light.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CameraRelativeLighting {
    pub camera: Option<Entity>,
    pub key_light: Option<Entity>,
}

/// A frame-local receipt from the existing direct-light preparation system.
/// Probe upload consumes it later in PrepareResources; never infer scope
/// from the requested preference alone.
#[derive(Resource, Default)]
pub struct PreparedCameraLighting {
    pub(crate) view: Option<Entity>,
}

impl PreparedCameraLighting {
    /// Exact render view admitted by the current frame's PBR light preparation.
    pub fn admitted_for(&self, view: Entity) -> bool {
        self.view == Some(view)
    }
}

pub(crate) fn extract_camera_relative_lighting(
    mut commands: Commands,
    policy: Extract<Option<Res<CameraRelativeLighting>>>,
) {
    commands.insert_resource(policy.as_deref().copied().unwrap_or_default());
    commands.insert_resource(PreparedCameraLighting::default());
}
