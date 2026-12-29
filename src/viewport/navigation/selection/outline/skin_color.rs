//! Selection tint for the extended-skin route without replacing its vertex pipeline.

use std::collections::{BTreeSet, HashMap, HashSet};

use bevy::asset::AssetId;
use bevy::prelude::*;
use bevy::render::render_resource::Face;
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
    opaque_tint: Option<Handle<ExtendedSkinMaterial>>,
    surface_tints: HashMap<AssetId<ExtendedSkinMaterial>, Handle<ExtendedSkinMaterial>>,
    color: Option<ColorRgb8>,
}

fn build_tinted_extended_base(
    authored: &StandardMaterial,
    selection_color: ColorRgb8,
) -> StandardMaterial {
    let mut base_color = color_from_rgb8(selection_color);
    let is_opaque = authored.alpha_mode == AlphaMode::Opaque;
    base_color.set_alpha(if is_opaque {
        1.0
    } else {
        authored.base_color.to_srgba().alpha
    });
    StandardMaterial {
        base_color,
        base_color_texture: if is_opaque {
            None
        } else {
            authored.base_color_texture.clone()
        },
        base_color_channel: authored.base_color_channel.clone(),
        alpha_mode: authored.alpha_mode,
        double_sided: authored.double_sided,
        cull_mode: authored.cull_mode,
        uv_transform: authored.uv_transform,
        perceptual_roughness: 1.0,
        ..default()
    }
}

fn uses_shared_opaque_tint(authored: &StandardMaterial) -> bool {
    authored.alpha_mode == AlphaMode::Opaque
        && !authored.double_sided
        && authored.cull_mode == Some(Face::Back)
}

fn resolve_extended_skin_tint(
    state: &mut SkinSelectionState,
    materials: &mut Assets<ExtendedSkinMaterial>,
    base_handle: &Handle<ExtendedSkinMaterial>,
    selection_color: ColorRgb8,
    shared_opaque: &Handle<ExtendedSkinMaterial>,
) -> Handle<ExtendedSkinMaterial> {
    let Some(authored) = materials.get(base_handle).map(|mat| mat.base.clone()) else {
        return shared_opaque.clone();
    };
    if uses_shared_opaque_tint(&authored) {
        return shared_opaque.clone();
    }
    let desired = build_tinted_extended_base(&authored, selection_color);
    let key = base_handle.id();
    if let Some(existing) = state.surface_tints.get(&key).cloned()
        && let Some(mut mat) = materials.get_mut(&existing)
    {
        mat.base = desired;
        return existing;
    }
    let handle = materials.add(ExtendedSkinMaterial {
        base: desired,
        extension: Default::default(),
    });
    state.surface_tints.insert(key, handle.clone());
    handle
}

/// Highlight extended-skin meshes while preserving their extra joint-influence
/// vertex pipeline as well as authored alpha-blended/masked textures, UVs, and
/// face policy.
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
    if state
        .opaque_tint
        .as_ref()
        .is_none_or(|handle| materials.get(handle).is_none())
    {
        state.opaque_tint = Some(materials.add(ExtendedSkinMaterial {
            base: StandardMaterial {
                base_color: color_from_rgb8(style.selection_color),
                perceptual_roughness: 1.0,
                ..default()
            },
            extension: Default::default(),
        }));
        state.color = Some(style.selection_color);
    }
    let Some(shared_opaque) = state.opaque_tint.clone() else {
        return;
    };
    if state.color != Some(style.selection_color) {
        let next_rgb = color_from_rgb8(style.selection_color);
        if let Some(mut material) = materials.get_mut(&shared_opaque) {
            material.base.base_color = next_rgb;
        }
        state.surface_tints.retain(|_, handle| {
            let Some(mut material) = materials.get_mut(handle) else {
                return false;
            };
            let alpha = material.base.base_color.to_srgba().alpha;
            let mut color = next_rgb;
            color.set_alpha(alpha);
            material.base.base_color = color;
            true
        });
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
            let tint = resolve_extended_skin_tint(
                &mut state,
                &mut materials,
                &base,
                style.selection_color,
                &shared_opaque,
            );
            if material.0 != tint {
                material.0 = tint.clone();
                commands
                    .entity(entity)
                    .insert(SkinSelectionOverride { base, tint });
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
