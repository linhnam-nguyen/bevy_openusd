//! Clipping/inspection orchestration. Ordinary hover and selection retain their bounded owner.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bevy::asset::{AssetEvent, AssetId};
use bevy::ecs::system::SystemState;
use bevy::mesh::{Mesh, Mesh3d};
use bevy::prelude::{Assets, Entity, Mat4, Mut, Res, Vec3, World};
use viewport_protocol::RenderMode;

use super::super::super::selection::{HoveredTarget, color::MAX_PRESENTATION_ENTITIES_PER_UPDATE};
use super::super::SectionBoxState;
use super::support::{
    SurfaceMaterialPlan, clear_recovered_clip_diagnostics, compose_clipped_route,
    plan_surface_variant, selected_meshes, surface_variant_key,
};
use super::transition::{SurfaceBindingSnapshot, SurfaceBindingTransition, SurfaceFrameSnapshot};
use super::{
    SectionClipDiagnostics, SectionClipMaterial, SectionClipPresentationKey,
    SectionClipProjectionState, SectionClipSystemParam, SectionClipUniform, SurfaceVariantKey,
};
use crate::cache::render_derivative::RenderDerivativeIndex;
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::presentation::material::{
    MaterialTransparencyRestoreParams, requires_canonical_triangle_order,
    restore_transparent_derivative_meshes,
};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::visualization::DisplayToggles;

#[derive(Clone, Copy)]
struct FrameIntent {
    mode: RenderMode,
    opacity: Option<f32>,
    clipping: bool,
    enabled: bool,
    stage_changed: bool,
    clipping_changed: bool,
    enabled_changed: bool,
    crop_changed: bool,
    crop_transform: Option<Mat4>,
    transform: Mat4,
}

pub(crate) type ClipSyncParams = (
    Res<'static, SectionBoxState>,
    Res<'static, ViewerSettingsState>,
    Res<'static, DisplayToggles>,
    Res<'static, HoveredTarget>,
    Res<'static, SceneAnchorIndex>,
    Option<Res<'static, crate::viewport::navigation::selection::SelectedTargets>>,
    SectionClipSystemParam<'static, 'static>,
);

/// The existing chained overlay slot is exclusive so preparation, material
/// writes, binding commits and geometric revision publication cannot be split
/// across a renderer extraction or another presentation system.
pub(crate) fn sync_section_box_clipping(
    world: &mut World,
    system: &mut SystemState<ClipSyncParams>,
    geometry_changes: &mut SystemState<super::geometry_commit::GeometryChanges<'static, 'static>>,
    material_transparency: &mut SystemState<MaterialTransparencyRestoreParams<'static, 'static>>,
) {
    restore_transparent_derivative_meshes(world, material_transparency);
    let source_stage = world
        .get_non_send::<usd_bevy::LiveStage>()
        .map(|stage| stage.stage_identity());
    let preparation_started = std::time::Instant::now();
    let (intent, active_work) = {
        let Ok((
            state,
            settings,
            toggles,
            hovered_target,
            scene_index,
            confirmed_selection,
            mut params,
        )) = system.get_mut(world)
        else {
            return;
        };
        let intent = begin_frame(&state, &toggles, &mut params, source_stage);
        let mut geometry = ingest_invalidations(&mut params, intent.enabled);
        let active_work = if !finish_idle_frame(&mut params, intent.enabled, geometry.is_empty()) {
            let (prepared_geometry, membership_changed) = prepare_presentation_work(
                &state,
                &settings,
                &hovered_target,
                &scene_index,
                confirmed_selection.as_deref(),
                &mut params,
                intent,
            );
            geometry.extend(prepared_geometry);
            let refresh_examined = params
                .projection
                .advance_refresh(intent.enabled, MAX_PRESENTATION_ENTITIES_PER_UPDATE);
            params.diagnostics.work.refresh_examined = refresh_examined;
            let audit_entities = collect_audit_entities(&mut params.projection, intent.enabled);
            Some((geometry, audit_entities, membership_changed))
        } else {
            params.diagnostics.work.preparation_time = preparation_started.elapsed();
            None
        };
        (intent, active_work)
    };
    let mut transitions = Vec::new();
    let mut translucent_candidates = Vec::new();
    let mut membership_changed = false;
    if let Some((geometry, audit_entities, candidates_changed)) = active_work {
        membership_changed = candidates_changed;
        let audit_routes = capture_binding_snapshots(world, audit_entities.iter().copied());
        let work = {
            let Ok((_, _, _, _, _, _, mut params)) = system.get_mut(world) else {
                return;
            };
            audit_material_routes(&mut params, intent.enabled, &audit_entities, &audit_routes);
            let work = params
                .projection
                .take_pending_work(geometry, MAX_PRESENTATION_ENTITIES_PER_UPDATE);
            params.diagnostics.work.preparation_time = preparation_started.elapsed();
            work
        };
        let work_routes = capture_binding_snapshots(world, work.iter().map(|&(entity, _)| entity));
        super::geometry_commit::admit_binding_checks(world, work.iter().map(|&(entity, _)| entity));
        let Ok((_, settings, _, _, _, _, mut params)) = system.get_mut(world) else {
            return;
        };
        let reconcile_started = std::time::Instant::now();
        reconcile_surfaces(
            &settings,
            &mut params,
            intent,
            work,
            &work_routes,
            &mut transitions,
            &mut translucent_candidates,
        );
        params.diagnostics.work.reconciliation_time = reconcile_started.elapsed();
    }
    let frame = SurfaceFrameSnapshot::capture(world);
    let fence = super::geometry_commit::GeometryFence::capture(
        world,
        geometry_changes,
        !transitions.is_empty(),
    );
    system.apply(world);

    let commit_started = std::time::Instant::now();
    let mut geometry_changed = membership_changed;
    for transition in transitions {
        geometry_changed |= transition.commit(world, &frame);
    }
    // A material transaction rejected by an observer can retain a valid old
    // wrapper. A real plane move still updates that wrapper's geometry; do not
    // publish a picking revision for a transform only the prepared plan saw.
    let same_stage = frame.is_current(world);
    let plane_writes =
        world.resource_scope(|world, mut projection: Mut<SectionClipProjectionState>| {
            let transform = if projection.clipped_entities.is_empty() {
                None
            } else if intent.clipping && same_stage {
                Some(intent.transform)
            } else {
                projection.last_clip_transform
            };
            let world_to_box = projection.section_world_to_box.unwrap_or_else(|| {
                if intent.clipping {
                    intent.transform.inverse()
                } else {
                    Mat4::IDENTITY
                }
            });
            let world_to_crop = projection.crop_world_to_box.unwrap_or_else(|| {
                intent
                    .crop_transform
                    .map_or(Mat4::IDENTITY, |matrix| matrix.inverse())
            });
            let mut writes = 0;
            if same_stage
                && (intent.crop_changed
                    || intent.clipping_changed
                    || (transform.is_some() && projection.last_clip_transform != transform))
            {
                projection.observe_material_boundary(world);
                let mut assets = world.resource_mut::<Assets<SectionClipMaterial>>();
                for (key, handle) in &projection.material_cache {
                    if !key.clipped && !key.cropped {
                        continue;
                    }
                    let uniform = SectionClipUniform {
                        world_to_box,
                        enabled: u32::from(key.clipped),
                        _padding: Vec3::ZERO,
                        world_to_crop,
                        crop_enabled: u32::from(key.cropped),
                        _crop_padding: Vec3::ZERO,
                    };
                    if assets
                        .get(handle)
                        .is_some_and(|material| material.extension.clip != uniform)
                        && let Some(mut material) = assets.get_mut(handle)
                    {
                        material.extension.clip = uniform;
                        writes += 1;
                    }
                }
                drop(assets);
                projection.acknowledge_clip_publication(world);
            }
            let accepted_transform = if same_stage {
                intent.clipping.then_some(intent.transform)
            } else {
                projection.last_clip_transform
            };
            projection.record_geometric_change(geometry_changed || !same_stage, accepted_transform);
            writes
        });
    restore_translucent_derivative_meshes(world, &translucent_candidates);
    fence.finish(world, geometry_changes, &frame);
    let mut projection = world.resource_mut::<SectionClipProjectionState>();
    projection.ordinary_variants.prune();
    let totals = projection.pending.totals();
    let previous = projection.last_queue_totals;
    projection.last_queue_totals = totals;
    let pending = projection.pending.len();
    let retirement_pending = projection.retirement_queue.len();
    let cached_variants = projection.material_cache.len();
    let active_users = projection.active_materials.len();
    drop(projection);
    // No resource_scope (which removes/reinserts a resource and may flush
    // callbacks) after the final geometry/material fence.
    let (obsolete_unsupported, obsolete_missing) = {
        let projection = world.resource::<SectionClipProjectionState>();
        let diagnostics = world.resource::<SectionClipDiagnostics>();
        let obsolete =
            |entity: &&Entity| !projection.requires_effect(**entity, intent.opacity.is_some());
        (
            diagnostics
                .unsupported_entities
                .iter()
                .filter(obsolete)
                .copied()
                .collect::<Vec<_>>(),
            diagnostics
                .missing_material_entities
                .iter()
                .filter(obsolete)
                .copied()
                .collect::<Vec<_>>(),
        )
    };
    {
        let mut diagnostics = world.resource_mut::<SectionClipDiagnostics>();
        for entity in obsolete_unsupported {
            diagnostics.unsupported_entities.remove(&entity);
        }
        for entity in obsolete_missing {
            diagnostics.missing_material_entities.remove(&entity);
        }
        diagnostics.work.shared_variant_writes += plane_writes;
        diagnostics.work.queue_insertions = totals.0.wrapping_sub(previous.0);
        diagnostics.work.queue_removals = totals.1.wrapping_sub(previous.1);
        diagnostics.work.pending = pending;
        diagnostics.work.retirement_pending = retirement_pending;
        diagnostics.work.cached_variants = cached_variants;
        diagnostics.work.active_users = active_users;
        diagnostics.work.commit_time = commit_started.elapsed();
        bevy::log::trace!(target: "usdview::section_box", work = ?diagnostics.work, "surface reconciliation");
    }
    let unsupported_count = super::candidates::unsupported_count(
        world.resource::<SectionClipProjectionState>(),
        world.resource::<SectionClipDiagnostics>(),
    );
    world
        .resource_mut::<SectionClipProjectionState>()
        .crop_unsupported_count = unsupported_count;
}

/// Generation-local lifecycle and material retirement run even when no work is pending.
fn begin_frame(
    state: &SectionBoxState,
    toggles: &DisplayToggles,
    params: &mut SectionClipSystemParam,
    source_stage: Option<(u64, u64)>,
) -> FrameIntent {
    let SectionClipSystemParam {
        projection,
        inspection,
        stage_info,
        crop,
        crop_geometry,
        diagnostics,
        clip_materials,
        ..
    } = params;
    let generation = stage_info.as_ref().map(|stage| stage.activation_generation);
    let source_changed = projection.last_source_stage != source_stage;
    let stage_changed = projection.last_stage_generation != generation || source_changed;
    let retired_source = source_changed && projection.last_source_stage.is_some();
    projection.last_stage_generation = generation;
    projection.last_source_stage = source_stage;
    if let Some(inspection) = inspection.as_mut() {
        if retired_source {
            // Document reload may retain the activation generation while
            // replacing the authoritative LiveStage.
            **inspection = Default::default();
        } else {
            inspection.retire_unless(generation);
        }
    }
    let mode = toggles.renderer.render_mode;
    let opacity = inspection
        .as_deref()
        .zip(generation)
        .and_then(|(inspection, generation)| inspection.opacity(generation, mode));
    let clipping = state.enabled && state.visible;
    if stage_changed {
        crop_geometry.retire_bounds();
    }
    let crop_pose = crop
        .as_ref()
        .filter(|crop| crop.enabled())
        .map(|crop| &crop.box_pose);
    let crop_transform = crop_pose.map(|pose| pose.transform.to_matrix());
    let crop_changed = projection.last_crop_transform != crop_transform;
    if crop_changed {
        projection.pick_revision = projection.pick_revision.wrapping_add(1);
        projection.last_crop_transform = crop_transform;
        projection.crop_world_to_box =
            crop_transform.and_then(super::candidates::qualified_inverse);
    }
    let enabled = clipping || opacity.is_some() || crop_pose.is_some();
    let clipping_changed = projection.last_clip_requested != clipping;
    let enabled_changed = projection.last_effect_enabled != enabled;
    projection.last_clip_requested = clipping;
    projection.last_effect_enabled = enabled;
    let budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    let retirement_started = std::time::Instant::now();
    let retirement_checks = projection.prune_retired_variants(clip_materials, budget);
    let retirement_time = retirement_started.elapsed();
    if stage_changed {
        // Pending intents and retry dependencies are generation-local. Existing
        // wrappers still need restoration in the geometric transaction below.
        projection.pending.clear();
        projection.refresh.clear();
        projection.membership_refresh.clear();
        projection.dependencies.clear_waiters();
        projection.retained_sources.clear();
        projection.route_audit_cursor = None;
        projection.hover_ancestry.clear();
        **diagnostics = super::SectionClipDiagnostics::default();
    }

    diagnostics.work = super::SectionClipWorkDiagnostics {
        retirement_checks,
        retirement_time,
        ..Default::default()
    };
    FrameIntent {
        mode,
        opacity,
        clipping,
        enabled,
        stage_changed,
        clipping_changed,
        enabled_changed,
        crop_changed,
        crop_transform,
        transform: state.transform.to_matrix(),
    }
}

/// Consume exact route removals and material asset events before preparing work.
fn ingest_invalidations(params: &mut SectionClipSystemParam, enabled: bool) -> BTreeSet<Entity> {
    let SectionClipSystemParam {
        projection,
        diagnostics,
        renderables,
        removed_meshes,
        removed_wrappers,
        standard_material_events,
        ..
    } = params;
    let budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    let mut geometry = BTreeSet::new();
    // Actual mesh/wrapper removals retire in the geometric lane. A stale
    // removal message must not tear down a replacement wrapper.
    for entity in removed_meshes.read().chain(removed_wrappers.read()) {
        if let Ok((_, _, clip, _, _, _, _)) = renderables.get(entity) {
            if clip.is_some() {
                continue;
            }
            if projection.active_entities.contains(&entity) {
                geometry.insert(entity);
            } else if enabled && projection.selected_meshes.contains(&entity) {
                projection.pending.extend([entity]);
            }
        } else {
            if projection.active_entities.contains(&entity) {
                geometry.insert(entity);
            }
            projection.selected_meshes.remove(&entity);
            projection.hovered_meshes.remove(&entity);
            projection.hover_ancestry.remove(&entity);
            projection.dependencies.clear_waiter(entity);
            clear_recovered_clip_diagnostics(diagnostics, entity);
        }
    }
    if let Some(events) = standard_material_events.as_mut() {
        let count = events.len();
        diagnostics.work.dependency_events = count;
        if count > budget {
            // Messages expire. Do not retain a partially consumed reader and
            // silently lose changes; a single epoch invalidates every cached
            // dependency and the existing fair cursor refreshes live users.
            events.clear();
            projection.invalidate_all_assets();
            diagnostics.work.coalesced_dependency_batches = 1;
        } else {
            let dirty_assets: HashSet<_> = events
                .read()
                .filter_map(|event| match event {
                    AssetEvent::Added { id }
                    | AssetEvent::Modified { id }
                    | AssetEvent::Removed { id } => Some(*id),
                    _ => None,
                })
                .collect();
            diagnostics.work.dependency_events_examined = count;
            diagnostics.work.dependency_users_examined =
                projection.invalidate_assets(dirty_assets, budget);
        }
    }
    geometry
}

fn finish_idle_frame(
    params: &mut SectionClipSystemParam,
    enabled: bool,
    geometry_empty: bool,
) -> bool {
    let SectionClipSystemParam {
        projection,
        diagnostics,
        crop_geometry,
        ..
    } = params;
    if !enabled
        && projection.active_entities.is_empty()
        && geometry_empty
        && projection.pending.is_empty()
        && projection.crop_candidates.is_empty()
        && projection.crop_outside.is_empty()
        && projection.outside_layers.is_empty()
        && projection.section_candidates.is_empty()
        && projection.section_outside.is_empty()
        && projection.geometry_pending.is_empty()
        && projection.geometry_retry.is_empty()
    {
        crop_geometry.retire_bounds();
        projection.crop_unsupported_count = 0;
        projection.last_presentation = None;
        projection.last_targets = None;
        projection.last_projection_generation = None;
        projection.selected_meshes.clear();
        projection.section_meshes.clear();
        projection.last_selection_targets = None;
        projection.last_section_binding_revision = None;
        projection.last_section_contextual = None;
        projection.hovered_meshes.clear();
        projection.hovered_root = None;
        projection.hovered_large = false;
        projection.pending.clear();
        projection.refresh.clear();
        projection.membership_refresh.clear();
        projection.dependencies.clear_waiters();
        projection.route_audit_cursor = None;
        projection.hover_ancestry.clear();
        let work = diagnostics.work;
        **diagnostics = super::SectionClipDiagnostics {
            work,
            ..Default::default()
        };
        return true;
    }
    false
}

/// Prepare current membership and geometric transactions without modifying render assets.
fn prepare_presentation_work(
    state: &SectionBoxState,
    settings: &ViewerSettingsState,
    hovered_target: &HoveredTarget,
    scene_index: &SceneAnchorIndex,
    confirmed_selection: Option<&crate::viewport::navigation::selection::SelectedTargets>,
    params: &mut SectionClipSystemParam,
    intent: FrameIntent,
) -> (BTreeSet<Entity>, bool) {
    let SectionClipSystemParam {
        projection,
        selected_projection,
        boundary_fallback,
        mesh_hierarchy,
        diagnostics,
        crop,
        crop_geometry,
        commands,
        ..
    } = params;
    let projection = &mut **projection;
    let FrameIntent {
        mode,
        opacity,
        clipping,
        enabled,
        stage_changed,
        clipping_changed,
        enabled_changed,
        crop_changed,
        transform,
        ..
    } = intent;
    let budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    let selection = settings.selection();
    let presentation = SectionClipPresentationKey {
        render_mode: mode,
        selection_color_enabled: selection.color_change_enabled,
        boundary_fallback_revision: boundary_fallback
            .as_deref()
            .map_or(0, |fallback| fallback.revision()),
        selection_color: selection.selection_color,
        hover_color_enabled: selection.hover_color_change_enabled,
        hover_color: selection.hover_color,
        hovered_anchor: hovered_target.anchor.clone(),
        inspection_opacity_bits: opacity.map(f32::to_bits),
    };
    let global_change = projection.last_presentation.as_ref().is_none_or(|old| {
        old.render_mode != presentation.render_mode
            || old.selection_color_enabled != presentation.selection_color_enabled
            || old.boundary_fallback_revision != presentation.boundary_fallback_revision
            || old.selection_color != presentation.selection_color
            || old.hover_color_enabled != presentation.hover_color_enabled
            || old.hover_color != presentation.hover_color
            || old.inspection_opacity_bits != presentation.inspection_opacity_bits
    });
    let scene_changed = projection.last_scene_revision != Some(scene_index.revision());
    let resident_changed = projection
        .last_resident_binding_revision
        .unwrap_or_default()
        != scene_index.resident_binding_revision();
    let selected_generation = selected_projection
        .as_ref()
        .map(|projection| projection.generation());
    let has_clip_geometry = clipping
        || !projection.section_candidates.is_empty()
        || !projection.section_outside.is_empty();
    let binding_revision = scene_index.resident_binding_revision();
    let contextual = state.has_context_targets();
    let confirmed_targets = if contextual {
        confirmed_selection.map_or(&[][..], |selection| selection.0.targets.as_slice())
    } else {
        state.targets.as_slice()
    };
    let section_scope_changed = projection.last_targets.as_ref() != Some(&state.targets)
        || scene_changed
        || projection.last_section_binding_revision != Some(binding_revision)
        || projection.last_section_contextual != Some(contextual);
    let selection_changed = projection.last_projection_generation != selected_generation
        || (selected_projection.is_none()
            && (projection
                .last_selection_targets
                .as_deref()
                .or(projection.last_targets.as_deref())
                != Some(confirmed_targets)
                || scene_changed
                || resident_changed))
        || stage_changed
        || (has_clip_geometry && projection.membership_refresh.is_pending());
    let hover_changed = projection.last_hovered_anchor.as_ref() != hovered_target.anchor.as_ref()
        || projection.last_hover_enabled != Some(selection.hover_color_change_enabled)
        || scene_changed
        || resident_changed
        || stage_changed
        || projection.last_presentation.is_none();
    let state_changed = projection.last_state_revision != Some(state.revision);
    let transform_changed =
        clipping && state_changed && projection.last_clip_transform != Some(transform);
    let mut geometry = BTreeSet::new();
    if selection_changed {
        let contiguous = !stage_changed
            && projection
                .last_projection_generation
                .and_then(|g| g.checked_add(1))
                == selected_generation;
        if let Some(selected) = selected_projection.as_ref() {
            let membership_count =
                selected.removed_renderables().len() + selected.added_renderables().len();
            let group_count = selected.changed_renderables().len();
            if !has_clip_geometry
                && (!contiguous
                    || projection.membership_refresh.is_pending()
                    || membership_count > budget)
            {
                projection.membership_refresh.request();
                // Group/selection-color policy can change even where union
                // membership did not. The bounded refresh revisits those rows.
                projection.refresh.request();
            } else if contiguous && !projection.membership_refresh.is_pending() {
                for entity in selected.removed_renderables() {
                    projection.selected_meshes.remove(entity);
                    if has_clip_geometry {
                        geometry.insert(*entity);
                    } else {
                        projection.pending.extend([*entity]);
                    }
                }
                for entity in selected.added_renderables() {
                    projection.selected_meshes.insert(*entity);
                    if has_clip_geometry {
                        geometry.insert(*entity);
                    } else {
                        projection.pending.extend([*entity]);
                    }
                }
                diagnostics.work.selection_membership_examined += membership_count;
                if group_count > budget {
                    projection.refresh.request();
                } else {
                    diagnostics.work.selection_membership_examined += group_count;
                    projection
                        .pending
                        .extend(selected.changed_renderables().iter().copied());
                }
            } else {
                // Only a genuine geometric catch-up requires the complete
                // membership in this update. Do not use this lane for opacity.
                let next = selected.renderable_order().clone();
                diagnostics.work.selection_membership_examined +=
                    next.len() + projection.selected_meshes.len();
                geometry.extend(
                    next.symmetric_difference(&projection.selected_meshes)
                        .copied(),
                );
                projection.selected_meshes = next;
                projection.membership_refresh.clear();
            }
        } else {
            // Legacy isolated callers without the production selection
            // projection require an explicit hierarchy rebuild. The normal
            // overlay plugin always supplies the incremental projection.
            let next: BTreeSet<_> = selected_meshes(confirmed_targets, scene_index, mesh_hierarchy)
                .into_iter()
                .collect();
            diagnostics.work.selection_membership_examined +=
                next.len() + projection.selected_meshes.len();
            if has_clip_geometry {
                geometry.extend(
                    next.symmetric_difference(&projection.selected_meshes)
                        .copied(),
                );
            } else {
                projection.pending.extend(
                    next.symmetric_difference(&projection.selected_meshes)
                        .copied(),
                );
            }
            projection.selected_meshes = next;
        }
    }
    if section_scope_changed || (!contextual && selection_changed) || clipping_changed {
        let next: HashSet<Entity> = if !clipping {
            HashSet::new()
        } else if contextual {
            selected_meshes(&state.targets, scene_index, mesh_hierarchy)
        } else {
            projection.selected_meshes.iter().copied().collect()
        };
        geometry.extend(
            next.symmetric_difference(&projection.section_meshes)
                .copied(),
        );
        projection.section_meshes = next;
        projection.last_targets = Some(state.targets.clone());
    }
    if !has_clip_geometry && let Some(selected) = selected_projection.as_ref() {
        diagnostics.work.selection_membership_examined +=
            projection.membership_refresh.advance_membership(
                &mut projection.selected_meshes,
                selected.renderable_order(),
                &mut projection.pending,
                budget,
            );
    }
    if hover_changed {
        projection.hover_revision = projection.hover_revision.wrapping_add(1);
        let root = if selection.hover_color_change_enabled {
            hovered_target
                .anchor
                .as_ref()
                .and_then(|target| scene_index.resolve(target))
        } else {
            None
        };
        let (next, examined) = super::work::bounded_hover_meshes(root, mesh_hierarchy, budget);
        diagnostics.work.hover_nodes_examined = examined;
        if projection.hovered_large || next.is_none() {
            // Large subtrees use the bounded membership cursor. Each entity
            // checks its current ancestry instead of materializing the subtree.
            projection.refresh.request();
        } else if let Some(ref next) = next {
            let delta: Vec<_> = next
                .symmetric_difference(&projection.hovered_meshes)
                .filter(|entity| {
                    projection.active_entities.contains(entity)
                        || (enabled && projection.selected_meshes.contains(entity))
                })
                .copied()
                .collect();
            projection.pending.extend(delta);
        }
        projection.hovered_large = next.is_none();
        projection.hovered_meshes = next.unwrap_or_default();
        projection.hovered_root = root;
    }
    if transform_changed || clipping_changed || stage_changed {
        projection.section_world_to_box = clipping
            .then_some(transform)
            .and_then(super::candidates::qualified_inverse);
    }
    let crop_pose = crop
        .as_ref()
        .filter(|crop| crop.enabled())
        .map(|crop| &crop.box_pose);
    // Existing selection deltas are occurrence-local candidate invalidations.
    let mut candidate_affected: HashSet<_> = geometry.iter().copied().collect();
    let pick_invalidated = super::candidates::reconcile(
        projection,
        crop_geometry,
        crop_pose,
        clipping.then_some(state),
        crop_changed || stage_changed,
        section_scope_changed || clipping_changed || transform_changed || stage_changed,
        &mut candidate_affected,
        commands,
    );
    geometry.extend(candidate_affected);
    // Shaded/UniformColor and coarse scene revisions are not geometric
    // transactions. Actual selected renderable additions/removals already
    // enter the geometric lane above. Mesh replacements preserve the clip
    // volume; scene/resident picking authority is versioned independently.
    // A local relation or transform change invalidates picking and its own
    // route, but does not supersede unrelated presentation work.
    let geometric_transaction =
        clipping_changed || crop_changed || transform_changed || stage_changed;
    if geometric_transaction {
        geometry.extend(projection.active_entities.iter().copied());
        if enabled {
            geometry.extend(projection.selected_meshes.iter().copied());
            geometry.extend(projection.crop_candidates.iter().copied());
            geometry.extend(projection.section_candidates.iter().copied());
        }
        // The complete current membership will be visited atomically.
        projection.refresh.clear();
    } else if enabled_changed || scene_changed || resident_changed || global_change {
        projection.refresh.request();
    }
    if selection_changed {
        projection.last_selection_targets = Some(confirmed_targets.to_vec());
    }
    projection.last_section_binding_revision = Some(binding_revision);
    projection.last_section_contextual = Some(contextual);
    projection.last_hovered_anchor = hovered_target.anchor.clone();
    projection.last_hover_enabled = Some(selection.hover_color_change_enabled);
    projection.last_state_revision = Some(state.revision);
    projection.last_scene_revision = Some(scene_index.revision());
    projection.last_resident_binding_revision = Some(scene_index.resident_binding_revision());
    projection.last_projection_generation = selected_generation;
    projection.last_presentation = Some(presentation);

    (geometry, pick_invalidated)
}

fn capture_binding_snapshots(
    world: &World,
    entities: impl IntoIterator<Item = Entity>,
) -> HashMap<Entity, SurfaceBindingSnapshot> {
    let mut routes = HashMap::new();
    for entity in entities {
        if let Ok(entity_ref) = world.get_entity(entity)
            && entity_ref.contains::<bevy::mesh::Mesh3d>()
        {
            routes.insert(entity, SurfaceBindingSnapshot::capture(&entity_ref));
        }
    }
    routes
}

fn collect_audit_entities(
    projection: &mut SectionClipProjectionState,
    enabled: bool,
) -> Vec<Entity> {
    let budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    let mut entities = Vec::with_capacity(budget);
    for _ in 0..budget {
        let next = super::work::next_member(
            &projection.active_entities,
            enabled.then_some(&projection.selected_meshes),
            projection.route_audit_cursor,
        );
        projection.route_audit_cursor = next;
        let Some(entity) = next else {
            break;
        };
        entities.push(entity);
    }
    entities
}

/// A fair cursor observes in-place route changes without archetype-wide Changed scans.
fn audit_material_routes(
    params: &mut SectionClipSystemParam,
    enabled: bool,
    audit_entities: &[Entity],
    binding_routes: &HashMap<Entity, SurfaceBindingSnapshot>,
) {
    let SectionClipSystemParam {
        projection,
        diagnostics,
        renderables,
        sources,
        product_overrides,
        standard_materials,
        ..
    } = params;
    // Component replacement is observed immediately. A bounded audit of only
    // the relevant union also detects handle mutations performed in place.
    // Compare IDs rather than relying on Changed ticks that may expire before
    // the cursor visits a member. An unchanged member is not reconciled.
    for &entity in audit_entities {
        diagnostics.work.audit_examined += 1;
        let Ok((_, standard, clip, underlying, original, base, _)) = renderables.get(entity) else {
            projection.pending.extend([entity]);
            continue;
        };
        let current = product_overrides
            .get(entity)
            .ok()
            .map(|override_mat| override_mat.0.id())
            .or_else(|| sources.get(entity).ok().map(|source| source.0.id()))
            .or_else(|| original.map(|material| material.0.id()))
            .or_else(|| base.map(|material| material.0.id()))
            .or_else(|| standard.map(|material| material.0.id()))
            .or_else(|| underlying.map(|material| material.0.id()));
        let previous = projection
            .active_materials
            .get(&entity)
            .copied()
            .or_else(|| projection.dependencies.waiting_key(entity));
        let Some(route) = binding_routes.get(&entity) else {
            projection.pending.extend([entity]);
            continue;
        };
        let eligible = standard.is_some() || clip.is_some() || sources.get(entity).is_ok();
        let foreign_changed = route.foreign != diagnostics.foreign_owned_entities.contains(&entity);
        let recovered = diagnostics.missing_material_entities.contains(&entity)
            && projection
                .dependencies
                .waiting_key(entity)
                .is_some_and(|key| {
                    standard_materials.get(key.authored).is_some()
                        && standard_materials.get(key.route).is_some()
                });
        let changed = foreign_changed
            || (projection.active_entities.contains(&entity)
                && !route.matches_binding(projection, entity))
            || (!route.foreign
                && (recovered
                    || previous.is_some_and(|key| current != Some(key.authored))
                    || (previous.is_none()
                        && eligible
                        && enabled
                        && !diagnostics.unsupported_entities.contains(&entity))));
        if changed {
            projection.pending.extend([entity]);
        }
    }
}

/// Reconcile the prepared atomic geometry transaction and bounded ordinary work.
/// Shared material variants are resolved at most once per key in this pass.
fn reconcile_surfaces(
    settings: &ViewerSettingsState,
    params: &mut SectionClipSystemParam,
    intent: FrameIntent,
    work: Vec<(Entity, bool)>,
    binding_routes: &HashMap<Entity, SurfaceBindingSnapshot>,
    transitions: &mut Vec<SurfaceBindingTransition>,
    translucent_candidates: &mut Vec<Entity>,
) {
    let SectionClipSystemParam {
        selection_material,
        hover_material,
        uniform_material,
        projection,
        selected_projection,
        boundary_fallback,
        diagnostics,
        standard_materials,
        clip_materials,
        renderables,
        sources,
        product_overrides,
        parents,
        ..
    } = params;
    let FrameIntent {
        mode,
        opacity,
        clipping,
        stage_changed,
        crop_transform,
        transform,
        ..
    } = intent;
    let selection = settings.selection();
    let force_color = |entity| {
        boundary_fallback
            .as_deref()
            .zip(selected_projection.as_deref())
            .is_some_and(|(fallback, projection)| fallback.contains_mesh(projection, entity))
    };
    let world_to_box = projection.section_world_to_box.unwrap_or_else(|| {
        if clipping {
            transform.inverse()
        } else {
            bevy::math::Mat4::IDENTITY
        }
    });
    let world_to_crop = projection.crop_world_to_box.unwrap_or_else(|| {
        crop_transform.map_or(bevy::math::Mat4::IDENTITY, |matrix| matrix.inverse())
    });
    let selection_handle = selection_material.as_ref().map(|material| &material.0);
    let hover_handle = hover_material.as_ref().map(|material| &material.0);
    let uniform_handle = uniform_material.as_ref().map(|material| &material.0);
    let mut resolved: HashMap<SurfaceVariantKey, Option<Arc<SurfaceMaterialPlan>>> = HashMap::new();
    let mut ancestry_budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    let attempts = work.len();
    let transition_start = transitions.len();
    for (entity, geometric) in work {
        if geometric {
            diagnostics.work.geometric_attempts += 1;
        } else {
            diagnostics.work.ordinary_attempts += 1;
        }
        // The incremental local membership is a work-discovery index, not
        // selection authority. A delayed catch-up must never re-inspect a
        // renderable already removed from the current projector.
        let selected = selected_projection.as_ref().map_or_else(
            || projection.selected_meshes.contains(&entity),
            |selected| selected.renderables().contains(&entity),
        );
        let excluded = projection.is_outside(entity);
        let in_section_scope = if projection.last_section_contextual == Some(true) {
            projection.section_meshes.contains(&entity)
        } else {
            selected
        };
        let section_clipped =
            !excluded && in_section_scope && projection.section_candidates.contains(&entity);
        let cropped = !excluded && projection.crop_candidates.contains(&entity);
        let entity_opacity = opacity.filter(|_| selected && !excluded);
        let desired = section_clipped || cropped || entity_opacity.is_some();
        let entity_uniform = SectionClipUniform {
            world_to_box,
            enabled: u32::from(section_clipped),
            _padding: Vec3::ZERO,
            world_to_crop,
            crop_enabled: u32::from(cropped),
            _crop_padding: Vec3::ZERO,
        };
        projection.dependencies.clear_waiter(entity);
        let Ok((_, standard, clip, underlying, original, selection_base, selection_override)) =
            renderables.get(entity)
        else {
            projection.hover_ancestry.remove(&entity);
            transitions.push(SurfaceBindingTransition::removed(entity));
            clear_recovered_clip_diagnostics(diagnostics, entity);
            continue;
        };
        let Some(&before) = binding_routes.get(&entity) else {
            transitions.push(SurfaceBindingTransition::removed(entity));
            continue;
        };
        if !desired
            && !projection.active_entities.contains(&entity)
            && !projection.geometry_pending.contains(&entity)
            && clip.is_none()
            && underlying.is_none()
            && (standard.is_some() || sources.get(entity).is_err())
        {
            projection.hover_ancestry.remove(&entity);
            clear_recovered_clip_diagnostics(diagnostics, entity);
            continue;
        }
        if before.foreign {
            projection.hover_ancestry.remove(&entity);
            transitions.push(SurfaceBindingTransition::release(
                entity,
                before,
                None,
                standard_materials,
            ));
            continue;
        }
        if diagnostics.foreign_owned_entities.remove(&entity) {
            diagnostics.unsupported_entities.remove(&entity);
        }
        let product_override = product_overrides.get(entity).ok();
        let source = sources.get(entity).ok();
        let has_effective_source = product_override.is_some() || source.is_some();
        // A live authored source can recover the standard route even after
        // a competing owner has released its explicit claim.
        if standard.is_none() && clip.is_none() && underlying.is_none() && !has_effective_source {
            if desired {
                diagnostics.unsupported_entities.insert(entity);
            }
            transitions.push(SurfaceBindingTransition::release(
                entity,
                before,
                None,
                standard_materials,
            ));
            continue;
        }
        let Some(current) = product_override
            .map(|override_mat| override_mat.0.clone())
            .or_else(|| source.map(|source| source.0.clone()))
            .or_else(|| standard.map(|material| material.0.clone()))
            .or_else(|| underlying.map(|material| material.0.clone()))
        else {
            if desired && diagnostics.unsupported_entities.insert(entity) {
                bevy::log::warn!(
                    "[section-box] renderable {entity:?} has no supported StandardMaterial route"
                );
            }
            transitions.push(SurfaceBindingTransition::release(
                entity,
                before,
                None,
                standard_materials,
            ));
            continue;
        };
        let hovered = if projection.hovered_large && selection.hover_color_change_enabled {
            let projection = &mut **projection;
            let examined_before = ancestry_budget;
            let result = super::work::advance_hover_ancestry(
                entity,
                projection.hovered_root,
                projection.hover_revision,
                parents,
                &mut projection.hover_ancestry,
                &mut ancestry_budget,
            );
            diagnostics.work.hover_ancestry_steps += examined_before - ancestry_budget;
            match result {
                Some(hovered) => hovered,
                None => {
                    if desired {
                        projection.pending.extend([entity]);
                        diagnostics.work.deferred_hover_attempts += 1;
                        if !geometric {
                            continue;
                        }
                    }
                    // A geometry transaction cannot wait on camera tint. Its
                    // plane/membership commits now; the latest tint catches up
                    // through the ordinary budgeted lane.
                    false
                }
            }
        } else {
            projection.hover_ancestry.remove(&entity);
            projection.hovered_meshes.contains(&entity)
        };
        let composed = compose_clipped_route(
            current,
            if has_effective_source { None } else { original },
            if has_effective_source {
                None
            } else {
                selection_base
            },
            !has_effective_source && selection_override.is_some(),
            selection.color_change_enabled || force_color(entity),
            selection_handle,
            selected,
            selection.hover_color_change_enabled,
            hover_handle,
            hovered,
            if product_override.is_some() {
                RenderMode::Shaded
            } else {
                mode
            },
            uniform_handle,
        );
        let requested_key = surface_variant_key(&composed, entity_uniform, entity_opacity);
        let live_source = standard_materials.get(requested_key.authored);
        let missing =
            live_source.is_none() || standard_materials.get(requested_key.route).is_none();
        let retained = if live_source.is_none() && !stage_changed {
            projection.retained_source(entity)
        } else {
            None
        };
        // A recovery wrapper is retained even on deselection/disable while
        // its dependencies are absent, but its latest intent is non-inspected
        // and non-clipped. It is not retained across a stage boundary.
        let recovering = missing
            && (desired || (!stage_changed && projection.active_entities.contains(&entity)));
        if recovering {
            projection.dependencies.wait_for(entity, requested_key);
            diagnostics.unsupported_entities.remove(&entity);
            if diagnostics.missing_material_entities.insert(entity) {
                bevy::log::warn!("[section-box] material dependency unavailable for {entity:?}");
            }
        }
        let tint = if requested_key.route == requested_key.authored {
            None
        } else if let Some(material) = standard_materials.get(requested_key.route) {
            Some(material.base_color)
        } else if selection_handle.is_some_and(|handle| handle.id() == requested_key.route) {
            Some(super::super::super::selection::color::color_from_rgb8(
                selection.selection_color,
            ))
        } else if hover_handle.is_some_and(|handle| handle.id() == requested_key.route) {
            Some(super::super::super::selection::color::color_from_rgb8(
                selection.hover_color,
            ))
        } else if uniform_handle.is_some_and(|handle| handle.id() == requested_key.route) {
            Some(crate::viewport::presentation::UNIFORM_COLOR)
        } else {
            // No current presentation template is qualified. Preserve authored
            // shading, and let the dependency event re-evaluate the route.
            None
        };
        let source =
            live_source.or_else(|| retained.as_ref().map(|snapshot| snapshot.material.as_ref()));
        let mut resolve = |projection: &mut SectionClipProjectionState, opacity| {
            let mut key = surface_variant_key(&composed, entity_uniform, opacity);
            key.recovery = retained.as_ref().map(|snapshot| snapshot.serial);
            if let Some(prepared) = resolved.get(&key) {
                return prepared.clone();
            }
            let source = source?;
            diagnostics.work.variant_preparations += 1;
            let route_color = standard_materials
                .get(key.route)
                .map(|material| material.base_color);
            let prepared = plan_surface_variant(
                key,
                source,
                retained.as_ref(),
                route_color,
                tint,
                clip_materials,
                &mut projection.material_cache,
                entity_uniform,
                opacity,
            );
            resolved.insert(key, prepared.clone());
            prepared
        };
        let mut unsupported_inspection = false;
        let prepared = if (desired && !missing) || (recovering && source.is_some()) {
            let result = resolve(projection, entity_opacity);
            if result.is_none() && entity_opacity.is_some() {
                unsupported_inspection = true;
                if entity_uniform.enabled != 0 || entity_uniform.crop_enabled != 0 || recovering {
                    resolve(projection, None)
                } else {
                    None
                }
            } else {
                result
            }
        } else {
            None
        };
        // Unsupported authored policies are not busy-retried; a real source
        // asset change or newer presentation intent may make them eligible.
        if unsupported_inspection {
            projection.dependencies.wait_for(entity, requested_key);
            if diagnostics
                .unsupported_inspection_materials
                .insert(requested_key.authored)
            {
                bevy::log::warn!(
                    "inspection transparency unavailable for material {:?}",
                    requested_key.authored
                );
            }
        }
        if let Some(plan) = prepared {
            let key = plan.key;
            if !missing {
                clear_recovered_clip_diagnostics(diagnostics, entity);
            }
            if !missing && !unsupported_inspection && entity_opacity.is_some() {
                diagnostics
                    .unsupported_inspection_materials
                    .remove(&key.authored);
            }
            if key.inspection || source.is_some_and(requires_canonical_triangle_order) {
                translucent_candidates.push(entity);
            }
            transitions.push(SurfaceBindingTransition::bind(
                entity, before, plan, composed,
            ));
        } else {
            if clip.is_some()
                || underlying.is_some()
                || (standard.is_none() && source.is_some())
                || (projection.geometry_pending.contains(&entity) && source.is_some())
            {
                // Capture ordinary route dependencies now. Reserve a new
                // variant only at commit, never mutate an existing shared asset.
                transitions.push(SurfaceBindingTransition::release(
                    entity,
                    before,
                    Some(composed),
                    standard_materials,
                ));
            } else if projection.active_entities.contains(&entity) {
                transitions.push(SurfaceBindingTransition::release(
                    entity,
                    before,
                    None,
                    standard_materials,
                ));
            }
            if !recovering {
                clear_recovered_clip_diagnostics(diagnostics, entity);
            }
        }
    }
    diagnostics.work.skipped += attempts - (transitions.len() - transition_start);
}

fn restore_translucent_derivative_meshes(world: &mut World, candidates: &[Entity]) {
    if candidates.is_empty() || !world.contains_resource::<RenderDerivativeIndex>() {
        return;
    }
    let mesh_ids: Vec<AssetId<Mesh>> = {
        let projection = world.resource::<SectionClipProjectionState>();
        let derivatives = world.resource::<RenderDerivativeIndex>();
        let clip_materials = world.get_resource::<Assets<SectionClipMaterial>>();
        candidates
            .iter()
            .copied()
            .filter(|entity| {
                projection.active_materials.get(entity).is_some_and(|key| {
                    key.inspection
                        || projection
                            .material_cache
                            .get(key)
                            .and_then(|handle| clip_materials.and_then(|assets| assets.get(handle)))
                            .is_some_and(|material| {
                                requires_canonical_triangle_order(&material.base)
                            })
                })
            })
            .filter_map(|entity| world.get::<Mesh3d>(entity).map(|mesh| mesh.0.id()))
            .filter(|mesh_id| derivatives.has_reordered_triangles(*mesh_id))
            .collect()
    };
    if mesh_ids.is_empty() {
        return;
    }
    world.resource_scope(|world, mut derivatives: Mut<RenderDerivativeIndex>| {
        if let Some(mut meshes) = world.get_resource_mut::<Assets<Mesh>>() {
            for mesh_id in mesh_ids {
                derivatives.restore_canonical_triangle_order(mesh_id, &mut meshes);
            }
        }
    });
}
