use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::material::ProjectedSourceMaterial;

use super::{
    MAX_PRESENTATION_ENTITIES_PER_UPDATE, PresentationOwner, SelectionBaseMaterial,
    SelectionColorOverride, SelectionColorOverrideState, SelectionColorPolicy, presentation_owner,
};
use crate::viewport::presentation::ProductMaterialOverride;

pub(super) fn apply_pending_color_work(
    state: &mut SelectionColorOverrideState,
    commands: &mut Commands,
    meshes: &mut Query<(
        Entity,
        &mut MeshMaterial3d<StandardMaterial>,
        Option<&SelectionBaseMaterial>,
        Option<&SelectionColorOverride>,
        Option<&ProjectedSourceMaterial>,
        Option<&ProductMaterialOverride>,
    )>,
    material_assets: &mut Assets<StandardMaterial>,
    selection_handle: &Handle<StandardMaterial>,
    hover_handle: &Handle<StandardMaterial>,
    selection: &SelectionColorPolicy,
) {
    for attempt in 0..MAX_PRESENTATION_ENTITIES_PER_UPDATE {
        // Alternate targeted work and the ordered sweep when both are ready.
        // A continuously edited low-ID entity cannot starve the sweep.
        let Some(entity) = state.take_color_work(selection.projection, attempt % 2 == 0) else {
            break;
        };
        state.last_affected_entities += 1;
        state.retire_stale_hover(entity);
        apply_color_entity(
            state,
            entity,
            commands,
            meshes,
            material_assets,
            selection_handle,
            hover_handle,
            selection,
        );
    }
}

fn apply_color_entity(
    state: &mut SelectionColorOverrideState,
    entity: Entity,
    commands: &mut Commands,
    meshes: &mut Query<(
        Entity,
        &mut MeshMaterial3d<StandardMaterial>,
        Option<&SelectionBaseMaterial>,
        Option<&SelectionColorOverride>,
        Option<&ProjectedSourceMaterial>,
        Option<&ProductMaterialOverride>,
    )>,
    material_assets: &mut Assets<StandardMaterial>,
    selection_handle: &Handle<StandardMaterial>,
    hover_handle: &Handle<StandardMaterial>,
    selection: &SelectionColorPolicy,
) {
    let Ok((_, material, base, marker, source, product_override)) = meshes.get_mut(entity) else {
        if state.applied_owners.remove(&entity).is_some() {
            let removed = state.applied_order.remove(&entity);
            debug_assert!(removed);
        }
        state.record_source(entity, None);
        return;
    };
    let source_id = product_override
        .map(|override_mat| override_mat.0.id())
        .or_else(|| source.map(|source| source.0.id()));
    apply_color_entity_with_parts(
        state,
        entity,
        commands,
        material,
        base,
        marker,
        source,
        product_override,
        material_assets,
        selection_handle,
        hover_handle,
        selection,
    );
    let source_id = state
        .applied_owners
        .contains_key(&entity)
        .then_some(source_id)
        .flatten();
    state.record_source(entity, source_id);
}

#[allow(clippy::too_many_arguments)]
fn apply_color_entity_with_parts(
    state: &mut SelectionColorOverrideState,
    entity: Entity,
    commands: &mut Commands,
    mut material: Mut<MeshMaterial3d<StandardMaterial>>,
    base: Option<&SelectionBaseMaterial>,
    marker: Option<&SelectionColorOverride>,
    source: Option<&ProjectedSourceMaterial>,
    product_override: Option<&ProductMaterialOverride>,
    material_assets: &mut Assets<StandardMaterial>,
    selection_handle: &Handle<StandardMaterial>,
    hover_handle: &Handle<StandardMaterial>,
    selection: &SelectionColorPolicy,
) {
    let force_color = selection
        .fallback
        .is_some_and(|fallback| fallback.contains_mesh(selection.projection, entity));
    let desired_owner = presentation_owner(
        force_color || (selection.enabled && selection.projection.renderables().contains(&entity)),
        state.is_hovered(entity),
    );
    let effective_source = product_override
        .map(|override_mat| &override_mat.0)
        .or_else(|| source.map(|projected| &projected.0));
    if let Some(source_handle) = effective_source {
        if desired_owner.is_none() && marker.is_none() {
            if state.applied_owners.remove(&entity).is_some() {
                state.applied_order.remove(&entity);
            }
            return;
        }
        let base_handle = if product_override.is_some() {
            source_handle.clone()
        } else {
            selection.uniform.map_or_else(
                || source_handle.clone(),
                |template| {
                    state
                        .variants
                        .resolve(material_assets, source_handle, template)
                },
            )
        };
        if let Some(owner) = desired_owner {
            let template = match owner {
                PresentationOwner::Selection => selection_handle,
                PresentationOwner::Hover => hover_handle,
            };
            let desired = state
                .variants
                .resolve(material_assets, source_handle, template);
            if material.0 != desired {
                material.0 = desired;
            }
            if marker.is_none() || base.is_none_or(|base| base.0 != base_handle) {
                commands
                    .entity(entity)
                    .insert((SelectionColorOverride, SelectionBaseMaterial(base_handle)));
            }
            if state.applied_owners.insert(entity, owner).is_none() {
                state.applied_order.insert(entity);
            }
        } else {
            if marker.is_some() {
                if material.0 != base_handle {
                    material.0 = base_handle;
                }
                commands
                    .entity(entity)
                    .remove::<(SelectionColorOverride, SelectionBaseMaterial)>();
            }
            if state.applied_owners.remove(&entity).is_some() {
                state.applied_order.remove(&entity);
            }
        }
        return;
    }
    if let Some(desired_owner) = desired_owner {
        let desired_handle = match desired_owner {
            PresentationOwner::Selection => selection_handle,
            PresentationOwner::Hover => hover_handle,
        };
        if let (Some(base), Some(_marker)) = (base, marker)
            && material.0 != *selection_handle
            && material.0 != *hover_handle
            && !state.variants.owns(&material.0)
            && material.0 != base.0
        {
            commands
                .entity(entity)
                .insert(SelectionBaseMaterial(material.0.clone()));
        }
        let material_is_presentation = material.0 == *selection_handle
            || material.0 == *hover_handle
            || state.variants.owns(&material.0);
        if !material_is_presentation && (marker.is_none() || base.is_none()) {
            commands.entity(entity).insert((
                SelectionColorOverride,
                SelectionBaseMaterial(material.0.clone()),
            ));
        }
        if material.0 != *desired_handle {
            material.0 = desired_handle.clone();
        }
        if state.applied_owners.insert(entity, desired_owner).is_none() {
            let inserted = state.applied_order.insert(entity);
            debug_assert!(inserted);
        }
    } else if let (Some(base), Some(_marker)) = (base, marker) {
        material.0 = base.0.clone();
        commands
            .entity(entity)
            .remove::<(SelectionColorOverride, SelectionBaseMaterial)>();
        if state.applied_owners.remove(&entity).is_some() {
            let removed = state.applied_order.remove(&entity);
            debug_assert!(removed);
        }
    } else if state.applied_owners.remove(&entity).is_some() {
        let removed = state.applied_order.remove(&entity);
        debug_assert!(removed);
    }
}
