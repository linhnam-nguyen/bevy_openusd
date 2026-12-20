//! Camera-relative studio light. Source light components and environment maps
//! remain owned by their ordinary projection routes. The vendored PBR light
//! preparation gates only their render-world contribution.
use bevy::camera::Projection;
use bevy::camera::visibility::RenderLayers;
use bevy::ecs::hierarchy::ChildOf;
use bevy::pbr::{AtmosphereSettings, CameraRelativeLighting};
use bevy::prelude::*;
use viewport_protocol::{RenderMode, ViewportEvent, ViewportEventEnvelope};

use super::{DisplayToggles, ViewerSettingsState, ViewportEventOutbox};
use crate::viewport::navigation::camera::{ArcballCamera, CameraMount};
use crate::viewport::navigation::input::ViewerInteractionGate;
use crate::viewport::stage::StageInfo;

const KEY_ILLUMINANCE_LUX: f32 = 5_000.0;

#[derive(Component)]
pub(super) struct CameraRelativeKeyLight;

/// Azimuth starts at camera-local +Z (toward the observer), increases toward
/// +X (screen right). Elevation is positive toward screen up. A Bevy sun
/// emits along local -Z; its +Z must point toward the apparent light source.
fn key_rotation(camera: Quat) -> Option<Quat> {
    if !camera.is_finite() || (camera.length_squared() - 1.0).abs() > 1e-4 {
        return None;
    }
    let azimuth = 315.0_f32.to_radians();
    let elevation = 45.0_f32.to_radians();
    let to_light = camera
        * Vec3::new(
            azimuth.sin() * elevation.cos(),
            elevation.sin(),
            azimuth.cos() * elevation.cos(),
        );
    Some(
        Transform::IDENTITY
            .looking_to(-to_light, camera * Vec3::Y)
            .rotation,
    )
}

/// Run after camera Update systems but before transform propagation and
/// Bevy's shadow/visibility preparation. No light is parented to the camera,
/// so it cannot inherit camera scaling or be retained in a USD subtree.
pub(super) fn sync_camera_relative_lighting(
    mut commands: Commands,
    mut policy: ResMut<CameraRelativeLighting>,
    mut settings: ResMut<ViewerSettingsState>,
    toggles: Res<DisplayToggles>,
    gate: ViewerInteractionGate,
    mount: Res<CameraMount>,
    stage: Option<Res<StageInfo>>,
    mut previous_generation: Local<Option<u64>>,
    cameras: Query<
        (
            Entity,
            &Camera,
            &Transform,
            Option<&Projection>,
            Option<&RenderLayers>,
            Has<ArcballCamera>,
            Has<ChildOf>,
            Has<AtmosphereSettings>,
        ),
        (With<Camera3d>, Without<CameraRelativeKeyLight>),
    >,
    mut keys: Query<
        (
            Entity,
            &mut DirectionalLight,
            &mut Transform,
            &mut RenderLayers,
        ),
        (With<CameraRelativeKeyLight>, Without<Camera3d>),
    >,
    mut outbox: Option<ResMut<ViewportEventOutbox>>,
) {
    let generation = stage.as_ref().map(|stage| stage.activation_generation);
    let switched = previous_generation.is_some() && *previous_generation != generation;
    *previous_generation = generation;
    let requested = settings.environment().camera_relative_lighting;
    let mut active_cameras = cameras.iter().filter(|(_, camera, ..)| camera.is_active);
    let candidate = active_cameras.next();
    let single = active_cameras.next().is_none();
    let admitted = if requested
        && single
        && !switched
        && !gate.locked()
        && matches!(*mount, CameraMount::Arcball)
        && !gate.transition()
        && !cfg!(feature = "solari")
        && toggles.renderer.render_mode == RenderMode::Shaded
    {
        candidate.and_then(
            |(entity, _, transform, projection, layers, arcball, parent, atmosphere)| {
                if !arcball
                    || parent
                    || atmosphere
                    || !matches!(
                        projection,
                        Some(Projection::Perspective(_) | Projection::Orthographic(_))
                    )
                {
                    return None;
                }
                Some((
                    entity,
                    key_rotation(transform.rotation)?,
                    layers.cloned().unwrap_or_default(),
                ))
            },
        )
    } else {
        None
    };
    let mut next = CameraRelativeLighting {
        camera: None,
        key_light: policy.key_light,
    };
    if let Some((camera, rotation, layers)) = admitted {
        let existing = if policy.camera == Some(camera) {
            match policy.key_light {
                Some(key) => keys.get_mut(key).ok(),
                None => None,
            }
        } else {
            None
        };
        let key = if let Some((key, mut light, mut transform, mut key_layers)) = existing {
            if light.shadow_maps_enabled != toggles.renderer.shadows {
                light.shadow_maps_enabled = toggles.renderer.shadows;
            }
            if light.illuminance != KEY_ILLUMINANCE_LUX {
                light.illuminance = KEY_ILLUMINANCE_LUX;
            }
            if light.color != Color::WHITE {
                light.color = Color::WHITE;
            }
            if transform.rotation != rotation {
                transform.rotation = rotation;
            }
            if *key_layers != layers {
                *key_layers = layers;
            }
            key
        } else {
            commands
                .spawn((
                    Name::new("Camera relative key light"),
                    CameraRelativeKeyLight,
                    DirectionalLight {
                        color: Color::WHITE,
                        illuminance: KEY_ILLUMINANCE_LUX,
                        shadow_maps_enabled: toggles.renderer.shadows,
                        ..default()
                    },
                    Transform::from_rotation(rotation),
                    layers,
                ))
                .id()
        };
        next = CameraRelativeLighting {
            camera: Some(camera),
            key_light: Some(key),
        };
    }
    // Remove only presentation-owned keys. The old identity is retained in
    // the inactive policy until the next admission, fencing stale extraction.
    for (entity, ..) in &mut keys {
        if next.camera.is_none() || next.key_light != Some(entity) {
            commands.entity(entity).try_despawn();
        }
    }
    if *policy != next {
        *policy = next;
    }
    let admitted = next.camera.is_some();
    if settings.0.camera_relative_lighting_admitted != admitted {
        settings.0.camera_relative_lighting_admitted = admitted;
        if let Some(outbox) = outbox.as_deref_mut() {
            outbox.push(ViewportEventEnvelope::new(
                None,
                ViewportEvent::ViewerSettingsChanged {
                    settings: settings.read_model(),
                },
            ));
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/lighting_tests.rs"]
mod tests;
