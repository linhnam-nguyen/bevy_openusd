//! Renderer-only shadow presentation for projected USD lights.
//!
//! The authored shadow capability is captured once per light. The viewer
//! toggle then gates Bevy's light components without writing back to USD.

use bevy::prelude::*;

use super::{DisplayToggles, OriginalShadowEnabled};
use crate::viewport::rendering::scene::projection_work::{
    DirectProjectionWork, ProjectionBatch, ProjectionWork,
};

const MIN_ADAPTIVE_SHADOW_MAP_SIZE: usize = 256;

/// Captured baseline cascade parameters for a directional light so adaptive
/// shadow scaling can reduce and cleanly restore cascades without losing
/// authored defaults.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub(super) struct BaselineShadowCascades {
    pub(super) num_cascades: usize,
    pub(super) first_cascade_far_bound: f32,
    pub(super) minimum_distance: f32,
    pub(super) overlap_proportion: f32,
    pub(super) maximum_distance: f32,
}

impl BaselineShadowCascades {
    pub(super) fn from_config(config: &bevy::light::CascadeShadowConfig) -> Self {
        let num_cascades = config.bounds.len().clamp(1, 4);
        let maximum_distance = config
            .bounds
            .last()
            .copied()
            .filter(|value| value.is_finite() && *value > config.minimum_distance)
            .unwrap_or(150.0);
        let first_cascade_far_bound = config
            .bounds
            .first()
            .copied()
            .filter(|value| value.is_finite() && *value > config.minimum_distance)
            .unwrap_or(10.0_f32.min(maximum_distance));
        Self {
            num_cascades,
            first_cascade_far_bound,
            minimum_distance: config.minimum_distance,
            overlap_proportion: config.overlap_proportion,
            maximum_distance,
        }
    }
}

#[derive(Resource, Debug, Clone, Copy)]
pub(super) struct ShadowProjectionState {
    applied_shadows: bool,
    baseline_shadow_map_size: Option<usize>,
    applied_shadow_map_size: Option<usize>,
    pub(super) applied_distance_scale: f32,
}

impl Default for ShadowProjectionState {
    fn default() -> Self {
        Self {
            applied_shadows: true,
            baseline_shadow_map_size: None,
            applied_shadow_map_size: None,
            applied_distance_scale: 1.0,
        }
    }
}

/// Computes a power-of-two shadow map resolution scaled from `baseline_size`.
pub(super) fn scaled_shadow_map_size(baseline_size: usize, scale: f32) -> usize {
    if !scale.is_finite() || (scale - 1.0).abs() <= f32::EPSILON {
        return baseline_size;
    }
    let min_size = baseline_size.min(MIN_ADAPTIVE_SHADOW_MAP_SIZE).max(1);
    let raw = ((baseline_size as f32) * scale.clamp(0.125, 1.0)).round() as usize;
    let clamped = raw.clamp(min_size, baseline_size.max(min_size));
    let pow2 = 1usize << (usize::BITS - 1 - clamped.leading_zeros());
    pow2.clamp(min_size, baseline_size.max(min_size))
}

/// Applies adaptive shadow map scaling while preserving and restoring the
/// exact baseline `DirectionalLightShadowMap.size`. Marks shadow-casting
/// `SpotLight`s changed when the shared resolution changes so spot shadow
/// views rebuild cleanly.
pub(super) fn sync_adaptive_shadow_map_size(
    projection: &mut ShadowProjectionState,
    shadow_map: &mut bevy::light::DirectionalLightShadowMap,
    spot_lights: &mut Query<&mut SpotLight>,
    scale: f32,
) {
    let baseline = match (
        projection.baseline_shadow_map_size,
        projection.applied_shadow_map_size,
    ) {
        (Some(baseline), Some(applied)) if applied == shadow_map.size => baseline,
        _ => {
            projection.baseline_shadow_map_size = Some(shadow_map.size);
            shadow_map.size
        }
    };
    let desired = scaled_shadow_map_size(baseline, scale);
    if shadow_map.size != desired {
        shadow_map.size = desired;
        for mut spot in spot_lights.iter_mut() {
            if spot.shadow_maps_enabled {
                spot.set_changed();
            }
        }
    }
    projection.applied_shadow_map_size = Some(shadow_map.size);
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/shadows_test_support.rs"]
pub(super) mod test_support;

pub(super) fn capture_original_shadow_settings(
    toggles: Res<DisplayToggles>,
    mut cmds: Commands,
    mut dir: Query<
        (
            Entity,
            &mut DirectionalLight,
            Option<&bevy::light::CascadeShadowConfig>,
            Option<&BaselineShadowCascades>,
        ),
        (
            Added<DirectionalLight>,
            Without<OriginalShadowEnabled>,
            Without<super::lighting::CameraRelativeKeyLight>,
        ),
    >,
    mut pt: Query<(Entity, &mut PointLight), (Added<PointLight>, Without<OriginalShadowEnabled>)>,
    mut sp: Query<(Entity, &mut SpotLight), (Added<SpotLight>, Without<OriginalShadowEnabled>)>,
) {
    for (entity, mut light, cascades, baseline) in &mut dir {
        let authored = light.shadow_maps_enabled;
        set_shadow_enabled(
            &mut light.shadow_maps_enabled,
            toggles.renderer.shadows && authored,
        );
        let mut entity_cmds = cmds.entity(entity);
        entity_cmds.insert(OriginalShadowEnabled(authored));
        if let (Some(cascades), None) = (cascades, baseline) {
            entity_cmds.insert(BaselineShadowCascades::from_config(cascades));
        }
    }
    for (entity, mut light) in &mut pt {
        let authored = light.shadow_maps_enabled;
        set_shadow_enabled(
            &mut light.shadow_maps_enabled,
            toggles.renderer.shadows && authored,
        );
        cmds.entity(entity).insert(OriginalShadowEnabled(authored));
    }
    for (entity, mut light) in &mut sp {
        let authored = light.shadow_maps_enabled;
        set_shadow_enabled(
            &mut light.shadow_maps_enabled,
            toggles.renderer.shadows && authored,
        );
        cmds.entity(entity).insert(OriginalShadowEnabled(authored));
    }
}

/// Reprojected source lights can change while the global toggle is unchanged.
pub(super) fn sync_reprojected_shadow_settings(
    toggles: Res<DisplayToggles>,
    mut directional: Query<
        (&mut DirectionalLight, &OriginalShadowEnabled),
        Changed<OriginalShadowEnabled>,
    >,
    mut points: Query<(&mut PointLight, &OriginalShadowEnabled), Changed<OriginalShadowEnabled>>,
    mut spots: Query<(&mut SpotLight, &OriginalShadowEnabled), Changed<OriginalShadowEnabled>>,
) {
    for (mut light, source) in &mut directional {
        set_shadow_enabled(
            &mut light.shadow_maps_enabled,
            toggles.renderer.shadows && source.0,
        );
    }
    for (mut light, source) in &mut points {
        set_shadow_enabled(
            &mut light.shadow_maps_enabled,
            toggles.renderer.shadows && source.0,
        );
    }
    for (mut light, source) in &mut spots {
        set_shadow_enabled(
            &mut light.shadow_maps_enabled,
            toggles.renderer.shadows && source.0,
        );
    }
}

pub(super) fn apply_shadow_toggle(
    toggles: Res<DisplayToggles>,
    projection: ResMut<ShadowProjectionState>,
    lights: ParamSet<(
        Query<(&mut DirectionalLight, &OriginalShadowEnabled)>,
        Query<(&mut PointLight, &OriginalShadowEnabled)>,
        Query<(&mut SpotLight, &OriginalShadowEnabled)>,
    )>,
) {
    apply_shadow_toggle_core(toggles, projection, lights, &mut DirectProjectionWork);
}

#[allow(clippy::too_many_arguments)]
fn apply_shadow_toggle_core(
    toggles: Res<DisplayToggles>,
    mut projection: ResMut<ShadowProjectionState>,
    mut lights: ParamSet<(
        Query<(&mut DirectionalLight, &OriginalShadowEnabled)>,
        Query<(&mut PointLight, &OriginalShadowEnabled)>,
        Query<(&mut SpotLight, &OriginalShadowEnabled)>,
    )>,
    work: &mut impl ProjectionWork,
) {
    let desired = toggles.renderer.shadows;
    let toggle_changed = projection.applied_shadows != desired;
    projection.applied_shadows = desired;

    if toggle_changed {
        work.execute(
            ProjectionBatch::ShadowTransition,
            &mut lights.p0(),
            |(mut light, authored)| {
                set_shadow_enabled(&mut light.shadow_maps_enabled, desired && authored.0);
            },
        );
        work.execute(
            ProjectionBatch::ShadowTransition,
            &mut lights.p1(),
            |(mut light, authored)| {
                set_shadow_enabled(&mut light.shadow_maps_enabled, desired && authored.0);
            },
        );
        work.execute(
            ProjectionBatch::ShadowTransition,
            &mut lights.p2(),
            |(mut light, authored)| {
                set_shadow_enabled(&mut light.shadow_maps_enabled, desired && authored.0);
            },
        );
    }
}

fn set_shadow_enabled(current: &mut bool, desired: bool) {
    if *current != desired {
        *current = desired;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/shadows_tests.rs"]
mod tests;
