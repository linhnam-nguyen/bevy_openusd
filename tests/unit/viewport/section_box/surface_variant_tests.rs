use super::support::{
    ComposedClipRoute, authored_handle, prepare_surface_variant, surface_variant_key,
};
use super::*;
use bevy::render::render_resource::Face;

// External fixture for pure variant construction and cache-lifetime assertions.
// Mirrors the production builder inputs without adding a fixture-only type.
#[allow(clippy::too_many_arguments)]
fn ensure_clip_material_with_dirty(
    composed: &ComposedClipRoute,
    standard_materials: &Assets<StandardMaterial>,
    clip_materials: &mut Assets<SectionClipMaterial>,
    material_cache: &mut std::collections::HashMap<SurfaceVariantKey, Handle<SectionClipMaterial>>,
    uniform: SectionClipUniform,
    opacity: Option<f32>,
    source_changed: bool,
) -> Option<(SurfaceVariantKey, Handle<SectionClipMaterial>)> {
    let authored = authored_handle(composed);
    let source = standard_materials.get(authored)?;
    let tint = if &composed.route != authored {
        Some(standard_materials.get(&composed.route)?.base_color)
    } else {
        None
    };
    prepare_surface_variant(
        surface_variant_key(composed, uniform, opacity),
        source,
        tint,
        clip_materials,
        material_cache,
        uniform,
        opacity,
        source_changed,
    )
}

#[test]
fn inspection_keeps_original_alpha_and_shadow_cull_policy() {
    let mut originals = Assets::<StandardMaterial>::default();
    let original = originals.add(StandardMaterial {
        alpha_mode: AlphaMode::Mask(0.35),
        cull_mode: Some(Face::Back),
        double_sided: false,
        ..Default::default()
    });
    let route = ComposedClipRoute::from_current(original.clone());
    let mut variants = Assets::<SectionClipMaterial>::default();
    let mut cache = HashMap::new();
    let (_, inspected) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut cache,
        SectionClipUniform::default(),
        Some(0.4),
        false,
    )
    .unwrap();
    let (_, ordinary) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut cache,
        SectionClipUniform::default(),
        None,
        false,
    )
    .unwrap();
    assert_ne!(inspected, ordinary);
    let material = variants.get(&inspected).unwrap();
    assert_eq!(material.base.alpha_mode, AlphaMode::Mask(0.35));
    assert_eq!(material.base.cull_mode, Some(Face::Back));
    assert!(material.base.double_sided);
    assert_eq!(
        material.extension.alpha_mode_override(),
        Some(AlphaMode::Blend)
    );
    assert_eq!(material.extension.surface.opacity, 0.4);
    assert!(!originals.get(&original).unwrap().double_sided);
    assert!(!variants.get(&ordinary).unwrap().base.double_sided);
    let (_, reused) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut cache,
        SectionClipUniform::default(),
        Some(0.6),
        false,
    )
    .unwrap();
    assert_eq!(reused, inspected);
    assert_eq!(
        variants.get(&reused).unwrap().extension.surface.opacity,
        0.6
    );
}

#[test]
fn geometric_revision_ignores_presentation_only_reconciliation() {
    let mut projection = SectionClipProjectionState::default();
    projection.record_geometric_change(false, None);
    assert_eq!(projection.pick_revision(), 0);
    projection.record_geometric_change(true, Some(Mat4::IDENTITY));
    let clipped_revision = projection.pick_revision();
    projection.record_geometric_change(false, Some(Mat4::IDENTITY));
    assert_eq!(projection.pick_revision(), clipped_revision);
    projection.record_geometric_change(false, Some(Mat4::from_translation(Vec3::X)));
    assert_eq!(projection.pick_revision(), clipped_revision + 1);
    projection.record_geometric_change(true, None);
    assert_eq!(projection.pick_revision(), clipped_revision + 2);
}

#[test]
fn clipped_presentation_budget_is_independent_of_geometric_work() {
    let mut projection = SectionClipProjectionState::default();
    let entities: BTreeSet<_> = (1..=1024)
        .map(|id| Entity::from_raw_u32(id).unwrap())
        .collect();
    projection.clipped_entities.extend(entities.iter().copied());
    projection.pending.extend(entities.iter().copied());
    projection.record_geometric_change(true, Some(Mat4::IDENTITY));
    let revision = projection.pick_revision();
    let geometry: BTreeSet<_> = entities.iter().take(7).copied().collect();
    let work = projection.take_pending_work(geometry, 256);
    assert_eq!(work.len(), 263);
    assert!(work[..7].iter().all(|(_, geometric)| *geometric));
    assert!(work[7..].iter().all(|(_, geometric)| !*geometric));
    assert_eq!(projection.pending.len(), 761);
    while !projection.pending.is_empty() {
        let work = projection.take_pending_work(BTreeSet::new(), 256);
        assert!(work.len() <= 256);
        assert!(work.iter().all(|(_, geometric)| !*geometric));
    }
    assert_eq!(projection.pick_revision(), revision);
}

#[test]
fn retirement_retries_delayed_handles_and_preserves_shared_variants() {
    let mut originals = Assets::<StandardMaterial>::default();
    let original = originals.add(StandardMaterial::default());
    let route = ComposedClipRoute::from_current(original);
    let mut variants = Assets::<SectionClipMaterial>::default();
    let mut projection = SectionClipProjectionState::default();
    let (key, held) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut projection.material_cache,
        SectionClipUniform::default(),
        None,
        false,
    )
    .unwrap();
    let id = held.id();
    let first = Entity::from_raw_u32(1).unwrap();
    let second = Entity::from_raw_u32(2).unwrap();
    projection.bind_wrapped(first, key);
    projection.bind_wrapped(second, key);
    projection.forget_wrapped(first);
    assert!(projection.retirement_queue.is_empty());
    projection.forget_wrapped(second);
    projection
        .dependencies
        .record_prepared(key, None, SurfacePresentationUniform::default());
    projection.prune_retired_variants(&mut variants, 256);
    assert!(projection.retired_variants.contains(&key));
    assert!(variants.get(id).is_some());
    projection.bind_wrapped(first, key);
    projection.prune_retired_variants(&mut variants, 256);
    assert!(!projection.retired_variants.contains(&key));
    assert!(variants.get(id).is_some());
    projection.forget_wrapped(first);
    projection.prune_retired_variants(&mut variants, 256);
    assert!(projection.retired_variants.contains(&key));
    drop(held);
    projection.prune_retired_variants(&mut variants, 256);
    assert!(!projection.retired_variants.contains(&key));
    assert!(projection.dependencies.stale(key));
    assert!(!projection.material_cache.contains_key(&key));
    assert!(variants.get(id).is_none());
}

#[test]
fn continuous_low_entity_invalidation_does_not_starve_high_entities() {
    let mut projection = SectionClipProjectionState::default();
    let entities: Vec<_> = (1..=1536)
        .map(|id| Entity::from_raw_u32(id).unwrap())
        .collect();
    projection.pending.extend(entities.iter().copied());
    let mut visited = HashSet::new();
    for _ in 0..6 {
        projection
            .pending
            .extend(entities.iter().take(256).copied());
        let work = projection.take_pending_work(BTreeSet::new(), 256);
        assert_eq!(work.len(), 256);
        visited.extend(work.into_iter().map(|(entity, _)| entity));
    }
    assert_eq!(visited.len(), entities.len());
    assert!(projection.pending.len() <= 256);
}

#[test]
fn superseding_shared_material_refresh_keeps_cursor_and_revisits_early_entities() {
    let mut projection = SectionClipProjectionState::default();
    let entities: Vec<_> = (1..=1280)
        .map(|id| Entity::from_raw_u32(id).unwrap())
        .collect();
    projection.selected_meshes.extend(entities.iter().copied());
    let mut visited = HashSet::new();
    for _ in 0..5 {
        projection.refresh.request();
        projection.advance_refresh(true, 256);
        let work = projection.take_pending_work(BTreeSet::new(), 256);
        assert_eq!(work.len(), 256);
        visited.extend(work.into_iter().map(|(entity, _)| entity));
    }
    assert_eq!(visited.len(), entities.len());
    // End the old pass, then cover the already visited entities again.
    projection.advance_refresh(true, 256);
    projection.advance_refresh(true, 256);
    let first = *projection.selected_meshes.first().unwrap();
    let next = projection.take_pending_work(BTreeSet::new(), 256);
    assert_eq!(next.len(), 256);
    assert!(next.iter().any(|(entity, _)| *entity == first));
}

#[test]
fn stage_reset_drops_queued_and_waiting_work() {
    let mut projection = SectionClipProjectionState::default();
    let mut originals = Assets::<StandardMaterial>::default();
    let authored = originals.add(StandardMaterial::default());
    let route = ComposedClipRoute::from_current(authored);
    let mut variants = Assets::<SectionClipMaterial>::default();
    let (key, _) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut projection.material_cache,
        SectionClipUniform::default(),
        None,
        false,
    )
    .unwrap();
    let entity = Entity::from_raw_u32(1).unwrap();
    projection.pending.extend([entity]);
    projection.dependencies.wait_for(entity, key);
    projection.refresh.request();
    projection.pending.clear();
    projection.refresh.clear();
    projection.dependencies.clear_waiters();
    projection.invalidate_assets([key.authored], 256);
    projection.advance_refresh(true, 256);
    assert!(projection.pending.is_empty());
}

#[test]
fn repeated_reactivation_does_not_accumulate_retirement_entries() {
    let mut projection = SectionClipProjectionState::default();
    let mut originals = Assets::<StandardMaterial>::default();
    let route = ComposedClipRoute::from_current(originals.add(StandardMaterial::default()));
    let mut variants = Assets::<SectionClipMaterial>::default();
    let (key, held) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut projection.material_cache,
        SectionClipUniform::default(),
        None,
        false,
    )
    .unwrap();
    let entity = Entity::from_raw_u32(1).unwrap();
    for _ in 0..2048 {
        projection.bind_wrapped(entity, key);
        projection.forget_wrapped(entity);
    }
    assert_eq!(projection.retirement_queue.len(), 1);
    assert_eq!(projection.retired_variants.len(), 1);
    projection.bind_wrapped(entity, key);
    projection.prune_retired_variants(&mut variants, 256);
    assert!(projection.retirement_queue.is_empty());
    assert_eq!(projection.active_variant_users.get(&key), Some(&1));
    assert!(variants.get(&held).is_some());
    projection.forget_wrapped(entity);
    let id = held.id();
    drop(held);
    projection.prune_retired_variants(&mut variants, 256);
    assert!(variants.get(id).is_none());
}

#[test]
fn coalesced_asset_epoch_invalidates_cached_dependency_without_scanning_keys() {
    let mut originals = Assets::<StandardMaterial>::default();
    let route = ComposedClipRoute::from_current(originals.add(StandardMaterial::default()));
    let mut variants = Assets::<SectionClipMaterial>::default();
    let mut projection = SectionClipProjectionState::default();
    let (key, _) = ensure_clip_material_with_dirty(
        &route,
        &originals,
        &mut variants,
        &mut projection.material_cache,
        SectionClipUniform::default(),
        None,
        false,
    )
    .unwrap();
    projection
        .dependencies
        .record_prepared(key, None, SurfacePresentationUniform::default());
    assert!(!projection.dependencies.stale(key));
    let entity = Entity::from_raw_u32(1).unwrap();
    projection.bind_wrapped(entity, key);
    projection.invalidate_all_assets();
    assert!(projection.dependencies.stale(key));
    assert_eq!(projection.pending.len(), 0);
    assert_eq!(projection.advance_refresh(true, 256), 1);
    assert_eq!(projection.pending.len(), 1);
}

#[test]
fn missed_selection_generations_catch_up_without_restarting_cursor() {
    use super::work::{PendingSurfaceWork, SurfaceRefresh};
    let desired: BTreeSet<_> = (1..=10_000)
        .map(|id| Entity::from_raw_u32(id).unwrap())
        .collect();
    let mut desired = desired;
    let mut current = BTreeSet::new();
    let mut pending = PendingSurfaceWork::default();
    let mut refresh = SurfaceRefresh::default();
    refresh.request();
    let low = Entity::from_raw_u32(1).unwrap();
    for tick in 0..40 {
        if tick % 2 == 0 {
            desired.remove(&low);
        } else {
            desired.insert(low);
        }
        refresh.request();
        assert!(refresh.advance_membership(&mut current, &desired, &mut pending, 256) <= 256);
        assert!(pending.take(BTreeSet::new(), 256).len() <= 256);
    }
    assert!(current.contains(&Entity::from_raw_u32(10_000).unwrap()));
    for _ in 0..100 {
        assert!(refresh.advance_membership(&mut current, &desired, &mut pending, 256) <= 256);
        pending.take(BTreeSet::new(), 256);
        if !refresh.is_pending() {
            break;
        }
    }
    assert_eq!(current, desired);
    assert!(!refresh.is_pending());
}

#[test]
fn sparse_geometry_cancellation_preserves_large_pending_fifo_without_tombstones() {
    let mut projection = SectionClipProjectionState::default();
    let entities: Vec<_> = (1..=100_000)
        .map(|id| Entity::from_raw_u32(id).unwrap())
        .collect();
    projection.pending.extend(entities.iter().copied());
    let cancelled = entities[50_000];
    let work = projection.take_pending_work(BTreeSet::from([cancelled]), 256);
    assert_eq!(work[0], (cancelled, true));
    assert_eq!(work.len(), 257);
    assert_eq!(projection.pending.len(), entities.len() - 257);
    assert_eq!(
        &work[1..],
        &entities[..256]
            .iter()
            .map(|entity| (*entity, false))
            .collect::<Vec<_>>()
    );
    projection.pending.extend([cancelled]);
    let mut last = None;
    while !projection.pending.is_empty() {
        let work = projection.take_pending_work(BTreeSet::new(), 256);
        assert!(work.len() <= 256);
        for (entity, geometric) in work {
            assert!(!geometric);
            last = Some(entity);
        }
    }
    assert_eq!(last, Some(cancelled));
    assert_eq!(
        projection.pending.totals(),
        (entities.len() + 1, entities.len() + 1)
    );
}

#[test]
fn clipped_opaque_material_overrides_alpha_mode_for_shadow_prepass_only() {
    use bevy::pbr::Material;

    let mut originals = Assets::<StandardMaterial>::default();
    let opaque = originals.add(StandardMaterial {
        alpha_mode: AlphaMode::Opaque,
        ..Default::default()
    });
    let masked = originals.add(StandardMaterial {
        alpha_mode: AlphaMode::Mask(0.35),
        ..Default::default()
    });
    let blended = originals.add(StandardMaterial {
        alpha_mode: AlphaMode::Blend,
        ..Default::default()
    });

    let mut variants = Assets::<SectionClipMaterial>::default();
    let mut cache = HashMap::new();

    let section_uniform = SectionClipUniform {
        enabled: 1,
        ..Default::default()
    };
    let crop_uniform = SectionClipUniform {
        crop_enabled: 1,
        ..Default::default()
    };

    let opaque_route = ComposedClipRoute::from_current(opaque.clone());

    // Section-clipped opaque surface uses Mask(0.0) override while keeping base Opaque.
    let (_, section_opaque) = ensure_clip_material_with_dirty(
        &opaque_route,
        &originals,
        &mut variants,
        &mut cache,
        section_uniform,
        None,
        false,
    )
    .unwrap();
    let section_mat = variants.get(&section_opaque).unwrap();
    assert_eq!(section_mat.base.alpha_mode, AlphaMode::Opaque);
    assert_eq!(
        section_mat.extension.alpha_mode_override(),
        Some(AlphaMode::Mask(0.0))
    );
    assert_eq!(section_mat.alpha_mode(), AlphaMode::Mask(0.0));

    // Crop-clipped opaque surface also uses Mask(0.0) override while keeping base Opaque.
    let (_, crop_opaque) = ensure_clip_material_with_dirty(
        &opaque_route,
        &originals,
        &mut variants,
        &mut cache,
        crop_uniform,
        None,
        false,
    )
    .unwrap();
    let crop_mat = variants.get(&crop_opaque).unwrap();
    assert_eq!(crop_mat.base.alpha_mode, AlphaMode::Opaque);
    assert_eq!(
        crop_mat.extension.alpha_mode_override(),
        Some(AlphaMode::Mask(0.0))
    );
    assert_eq!(crop_mat.alpha_mode(), AlphaMode::Mask(0.0));

    // Unclipped opaque surface has no alpha-mode override.
    let (_, unclipped_opaque) = ensure_clip_material_with_dirty(
        &opaque_route,
        &originals,
        &mut variants,
        &mut cache,
        SectionClipUniform::default(),
        None,
        false,
    )
    .unwrap();
    let unclipped_mat = variants.get(&unclipped_opaque).unwrap();
    assert_eq!(unclipped_mat.base.alpha_mode, AlphaMode::Opaque);
    assert_eq!(unclipped_mat.extension.alpha_mode_override(), None);
    assert_eq!(unclipped_mat.alpha_mode(), AlphaMode::Opaque);

    // Clipped Blend and Mask(0.35) materials retain None override (base mode stays intact).
    let masked_route = ComposedClipRoute::from_current(masked);
    let (_, clipped_masked) = ensure_clip_material_with_dirty(
        &masked_route,
        &originals,
        &mut variants,
        &mut cache,
        section_uniform,
        None,
        false,
    )
    .unwrap();
    let masked_mat = variants.get(&clipped_masked).unwrap();
    assert_eq!(masked_mat.extension.alpha_mode_override(), None);
    assert_eq!(masked_mat.alpha_mode(), AlphaMode::Mask(0.35));

    let blended_route = ComposedClipRoute::from_current(blended.clone());
    let (_, clipped_blended) = ensure_clip_material_with_dirty(
        &blended_route,
        &originals,
        &mut variants,
        &mut cache,
        crop_uniform,
        None,
        false,
    )
    .unwrap();
    let blended_mat = variants.get(&clipped_blended).unwrap();
    assert_eq!(blended_mat.extension.alpha_mode_override(), None);
    assert_eq!(blended_mat.alpha_mode(), AlphaMode::Blend);

    // Inspection transparency always wins over the clipped opaque Mask(0.0) override.
    let (_, inspected_opaque) = ensure_clip_material_with_dirty(
        &opaque_route,
        &originals,
        &mut variants,
        &mut cache,
        section_uniform,
        Some(0.45),
        false,
    )
    .unwrap();
    let inspected_mat = variants.get(&inspected_opaque).unwrap();
    assert_eq!(inspected_mat.base.alpha_mode, AlphaMode::Opaque);
    assert_eq!(
        inspected_mat.extension.alpha_mode_override(),
        Some(AlphaMode::Blend)
    );
    assert_eq!(inspected_mat.alpha_mode(), AlphaMode::Blend);

    // Updating a cached Blend source in-place to Opaque refreshes base_alpha_is_opaque.
    originals.get_mut(&blended).unwrap().alpha_mode = AlphaMode::Opaque;
    let (_, refreshed) = ensure_clip_material_with_dirty(
        &blended_route,
        &originals,
        &mut variants,
        &mut cache,
        crop_uniform,
        None,
        true,
    )
    .unwrap();
    assert_eq!(refreshed, clipped_blended);
    let refreshed_mat = variants.get(&refreshed).unwrap();
    assert_eq!(refreshed_mat.base.alpha_mode, AlphaMode::Opaque);
    assert_eq!(
        refreshed_mat.extension.alpha_mode_override(),
        Some(AlphaMode::Mask(0.0))
    );
}
