//! Selection tint for the extended-skin route without replacing its vertex pipeline.

use std::collections::{BTreeSet, HashSet};

use bevy::prelude::*;
use usd_bevy::ExtendedSkinMaterial;
use viewport_protocol::ColorRgb8;

use super::{
    MAX_PRESENTATION_ENTITIES_PER_UPDATE, SelectedRenderableProjection, SelectedTargets,
    SelectionBoundaryFallback, color_from_rgb8,
};
use crate::viewport::presentation::ViewerSettingsState;

#[derive(Component, Clone, Debug)]
pub(crate) struct SkinSelectionOverride {
    pub(super) base: Handle<ExtendedSkinMaterial>,
    pub(super) tint: Handle<ExtendedSkinMaterial>,
}

#[derive(Default)]
pub(crate) struct SkinSelectionState {
    key: Option<(u64, u64, u64, bool, ColorRgb8)>,
    applied: HashSet<Entity>,
    pending: BTreeSet<Entity>,
    tint: Option<Handle<ExtendedSkinMaterial>>,
    color: Option<ColorRgb8>,
}

/// Use one shared extended-skin highlight asset, retaining the original handle
/// on each affected entity. Do not replace an extended-skin mesh with a
/// StandardMaterial (which cannot evaluate its extra joint influences).
pub(crate) fn sync_skin_selection_color_overrides(
    selection: Res<SelectedTargets>,
    projection: Res<SelectedRenderableProjection>,
    settings: Res<ViewerSettingsState>,
    fallback: Res<SelectionBoundaryFallback>,
    materials: Option<ResMut<Assets<ExtendedSkinMaterial>>>,
    mut state: Local<SkinSelectionState>,
    mut meshes: ParamSet<(
        Query<Entity, (With<Mesh3d>, Changed<MeshMaterial3d<ExtendedSkinMaterial>>)>,
        Query<
            (
                &mut MeshMaterial3d<ExtendedSkinMaterial>,
                Option<&SkinSelectionOverride>,
            ),
            With<Mesh3d>,
        >,
    )>,
    mut removed: RemovedComponents<MeshMaterial3d<ExtendedSkinMaterial>>,
    mut commands: Commands,
) {
    let style = settings.selection();
    let key = (
        selection.revision(),
        projection.generation(),
        fallback.revision(),
        style.color_change_enabled,
        style.selection_color,
    );
    if state.key != Some(key) {
        let mut pending = state.applied.iter().copied().collect::<BTreeSet<_>>();
        let skin_meshes = meshes.p1();
        pending.extend(
            projection
                .renderables()
                .iter()
                .copied()
                .filter(|entity| skin_meshes.get(*entity).is_ok()),
        );
        state.pending.extend(pending);
        state.key = Some(key);
    }
    for entity in meshes.p0().iter().chain(removed.read()) {
        if state.applied.contains(&entity) || projection.renderables().contains(&entity) {
            state.pending.insert(entity);
        }
    }
    let Some(mut materials) = materials else {
        return;
    };
    if state.pending.is_empty() {
        return;
    }
    // The existing ordinary selection route uses an opaque shared highlight.
    // Keep that presentation behavior, but retain the extended vertex extension.
    if state
        .tint
        .as_ref()
        .is_none_or(|handle| materials.get(handle).is_none())
    {
        state.tint = Some(materials.add(ExtendedSkinMaterial {
            base: StandardMaterial {
                base_color: color_from_rgb8(style.selection_color),
                perceptual_roughness: 1.0,
                ..default()
            },
            extension: Default::default(),
        }));
        state.color = Some(style.selection_color);
    }
    let Some(tint) = state.tint.clone() else {
        return;
    };
    if state.color != Some(style.selection_color) {
        if let Some(mut material) = materials.get_mut(&tint) {
            material.base.base_color = color_from_rgb8(style.selection_color);
        }
        state.color = Some(style.selection_color);
    }
    let mut meshes = meshes.p1();
    for _ in 0..MAX_PRESENTATION_ENTITIES_PER_UPDATE {
        let Some(entity) = state.pending.pop_first() else {
            break;
        };
        let Ok((mut material, owner)) = meshes.get_mut(entity) else {
            state.applied.remove(&entity);
            // A route change may remove the material but keep the entity.
            if let Ok(mut entity) = commands.get_entity(entity) {
                entity.remove::<SkinSelectionOverride>();
            }
            continue;
        };
        let wanted = fallback.contains_mesh(&projection, entity)
            || (style.color_change_enabled && projection.renderables().contains(&entity));
        if wanted {
            let base = owner
                .filter(|owner| owner.tint == material.0)
                .map_or_else(|| material.0.clone(), |owner| owner.base.clone());
            if material.0 != tint {
                material.0 = tint.clone();
                commands.entity(entity).insert(SkinSelectionOverride {
                    base,
                    tint: tint.clone(),
                });
            }
            state.applied.insert(entity);
        } else {
            if let Some(owner) = owner {
                if material.0 == owner.tint {
                    material.0 = owner.base.clone();
                }
                commands.entity(entity).remove::<SkinSelectionOverride>();
            }
            state.applied.remove(&entity);
        }
    }
}
