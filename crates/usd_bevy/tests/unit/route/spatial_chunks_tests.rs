use std::sync::Arc;

use super::*;

#[test]
fn morton_spatial_ordering_groups_nearby_instances_into_tight_chunks() {
    use super::super::{GpuInstance, PackedRow};
    use bevy::math::{Quat, Vec3, Vec4};

    // Interleave logical IDs across two distant clusters (around x=0 and x=1000).
    let mut rows = vec![
        PackedRow {
            logical_id: 1,
            transform: GpuInstance::new(Vec3::new(0.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 2,
            transform: GpuInstance::new(Vec3::new(1000.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 3,
            transform: GpuInstance::new(Vec3::new(1.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 4,
            transform: GpuInstance::new(Vec3::new(1001.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
    ];

    order_rows_spatially(&mut rows);
    let ids: Vec<i64> = rows.iter().map(|row| row.logical_id).collect();
    assert_eq!(ids, vec![1, 3, 2, 4]);

    let first_instances: Vec<_> = rows[..2].iter().map(|row| row.transform).collect();
    let second_instances: Vec<_> = rows[2..].iter().map(|row| row.transform).collect();
    let enabled = [1u32, 1u32];
    let sphere = Vec4::new(0.0, 0.0, 0.0, 1.0);
    let first_bounds = conservative_chunk_bounds(&first_instances, &enabled, sphere);
    let second_bounds = conservative_chunk_bounds(&second_instances, &enabled, sphere);

    // Chunks are cleanly separated in space rather than spanning [0..1001].
    assert!(first_bounds.max().x < 10.0);
    assert!(second_bounds.min().x > 990.0);
}

#[test]
fn conservative_chunk_bounds_skips_disabled_and_non_finite_rows() {
    use super::super::GpuInstance;
    use bevy::math::{Quat, Vec3, Vec4};

    let instances = [
        GpuInstance::new(Vec3::new(100_000.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        GpuInstance::new(Vec3::new(-500.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        GpuInstance::new(Vec3::new(f32::NAN, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
    ];
    let enabled = [1u32, 0u32, 1u32];
    let bounds = conservative_chunk_bounds(&instances, &enabled, Vec4::new(0.0, 0.0, 0.0, 2.0));

    assert!(bounds.min().x <= 99_998.0);
    assert!(bounds.max().x >= 100_002.0);
    assert!(bounds.min().x > 0.0);
}

#[test]
fn coalesced_dirty_ranges_merges_small_gaps_and_handles_mismatched_lengths() {
    let old = [0u32, 1, 2, 3, 4, 5, 6, 7];
    let mut new = old;
    new[0] = 10;
    new[2] = 20;
    new[6] = 60;

    // Gap=0 keeps every dirty index separate; gap=1 coalesces [0, 2] into 0..3.
    assert_eq!(
        coalesced_dirty_ranges(&old, &new, 0),
        vec![0..1, 2..3, 6..7]
    );
    assert_eq!(coalesced_dirty_ranges(&old, &new, 1), vec![0..3, 6..7]);
    // Exact boundary check between index 2 (end=3) and index 6 (gap=3):
    // max_gap=2 (gap == max_gap + 1) stays split; max_gap=3 (gap == max_gap) coalesces.
    assert_eq!(coalesced_dirty_ranges(&old, &new, 2), vec![0..3, 6..7]);
    assert_eq!(coalesced_dirty_ranges(&old, &new, 3), vec![0..7]);
    assert!(coalesced_dirty_ranges(&old, &old, 4).is_empty());

    // Length mismatch falls back safely to full upload range without panicking.
    assert_eq!(coalesced_dirty_ranges(&old[..2], &new, 1), vec![0..8]);
}

#[test]
fn checked_indirect_args_validates_bounds_and_first_instance_feature() {
    use bevy::render::render_resource::WgpuFeatures;

    assert_eq!(std::mem::size_of::<IndexedDrawArgs>(), 20);
    assert_eq!(std::mem::align_of::<IndexedDrawArgs>(), 4);

    let valid =
        checked_indirect_args(36, 4, 12, 24, 0, WgpuFeatures::empty()).expect("valid draw args");
    assert_eq!(
        valid,
        IndexedDrawArgs {
            index_count: 36,
            instance_count: 4,
            first_index: 12,
            base_vertex: 24,
            first_instance: 0,
        }
    );

    assert!(checked_indirect_args(0, 4, 0, 0, 0, WgpuFeatures::empty()).is_none());
    assert!(checked_indirect_args(10, 1, u32::MAX - 5, 0, 0, WgpuFeatures::empty()).is_none());
    assert!(
        checked_indirect_args(36, 1, 0, (i32::MAX as u32) + 1, 0, WgpuFeatures::empty()).is_none()
    );
    assert!(checked_indirect_args(36, 1, 0, 0, 2, WgpuFeatures::empty()).is_none());
    assert!(checked_indirect_args(36, 1, 0, 0, 2, WgpuFeatures::INDIRECT_FIRST_INSTANCE).is_some());
}

#[test]
fn morton_spatial_ordering_preserves_all_21_bit_interleave_planes() {
    use super::super::{GpuInstance, PackedRow};
    use bevy::math::{Quat, Vec3};

    let max_coord = ((1u64 << 21) - 1) as f32;
    // Place bounding endpoints at (0,0,0) and (2^21-1, 2^21-1, 2^21-1) so inv_extent == 1.0.
    // Assign strictly descending logical_ids to catch any lost Morton bit via tie-break inversion.
    let mut rows = vec![
        PackedRow {
            logical_id: 100,
            transform: GpuInstance::new(Vec3::new(0.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 90,
            transform: GpuInstance::new(Vec3::new(1.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 80,
            transform: GpuInstance::new(Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 70,
            transform: GpuInstance::new(Vec3::new(1.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 60,
            transform: GpuInstance::new(Vec3::new(0.0, 0.0, 1.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 50,
            transform: GpuInstance::new(
                Vec3::new(max_coord - 1.0, max_coord, max_coord),
                Quat::IDENTITY,
                Vec3::ONE,
            ),
            enabled: 1,
        },
        PackedRow {
            logical_id: 40,
            transform: GpuInstance::new(
                Vec3::new(max_coord, max_coord, max_coord),
                Quat::IDENTITY,
                Vec3::ONE,
            ),
            enabled: 1,
        },
    ];

    order_rows_spatially(&mut rows);
    let ids: Vec<i64> = rows.iter().map(|row| row.logical_id).collect();
    // Morton codes: (0,0,0)->0, (1,0,0)->1, (0,1,0)->2, (1,1,0)->3, (0,0,1)->4,
    // (2^21-2,max,max)->(1<<63)-2, (max,max,max)->(1<<63)-1.
    assert_eq!(ids, vec![100, 90, 80, 70, 60, 50, 40]);

    // Verify every single bit plane 0..21 separates X < Y < Z strictly.
    for bit in 0..21u32 {
        let step = (1u32 << bit) as f32;
        let mut bit_rows = vec![
            PackedRow {
                logical_id: 5,
                transform: GpuInstance::new(Vec3::ZERO, Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            },
            PackedRow {
                logical_id: 4,
                transform: GpuInstance::new(Vec3::new(step, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            },
            PackedRow {
                logical_id: 3,
                transform: GpuInstance::new(Vec3::new(0.0, step, 0.0), Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            },
            PackedRow {
                logical_id: 2,
                transform: GpuInstance::new(Vec3::new(0.0, 0.0, step), Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            },
            PackedRow {
                logical_id: 1,
                transform: GpuInstance::new(Vec3::splat(max_coord), Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            },
        ];
        order_rows_spatially(&mut bit_rows);
        let bit_ids: Vec<i64> = bit_rows.iter().map(|row| row.logical_id).collect();
        assert_eq!(bit_ids, vec![5, 4, 3, 2, 1], "bit plane {bit} collapsed");
    }
}

#[test]
fn prototype_reconcile_reuses_chunk_id_on_translation_edits_and_resorts_on_structural_change() {
    use super::super::{
        GpuInstance, PackedRow, PreparedGpuMesh, UsdInstancedDraw, existing_draws,
        previous_prototype_orders, reconcile_draws,
    };
    use bevy::asset::{Assets, RenderAssetUsages};
    use bevy::math::{Mat4, Quat, Vec3};
    use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
    use bevy::pbr::StandardMaterial;
    use bevy::prelude::{Transform, World};

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();

    let mut triangle = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    triangle.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    triangle.insert_indices(Indices::U32(vec![0, 1, 2]));
    let mesh_handle = world.resource_mut::<Assets<Mesh>>().add(triangle.clone());
    let material_handle = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let prepared = vec![
        PreparedGpuMesh::new(mesh_handle, &triangle, material_handle, Mat4::IDENTITY)
            .expect("triangle prototype prepares for GPU instancing"),
    ];
    let instancer = world.spawn(Transform::IDENTITY).id();
    let instancer_path: Arc<str> = Arc::from("/World/Instancer");
    let capacity = 16usize;

    // 1. Initial publish uses spatial Morton order: [1, 3, 2, 4].
    let mut rows = vec![
        PackedRow {
            logical_id: 1,
            transform: GpuInstance::new(Vec3::new(0.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 2,
            transform: GpuInstance::new(Vec3::new(1000.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 3,
            transform: GpuInstance::new(Vec3::new(1.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 4,
            transform: GpuInstance::new(Vec3::new(1001.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
    ];
    let initial_orders = previous_prototype_orders(&world, instancer, capacity);
    let sphere = Vec4::new(0.5, 0.5, 0.0, 1.0);
    let (_, initial_spatial) = order_rows_for_prototype(
        &mut rows,
        initial_orders.get(&0).map(Vec::as_slice),
        capacity,
        sphere,
        None,
    );
    let mut prev = existing_draws(&world, instancer);
    reconcile_draws(
        &mut world,
        instancer,
        instancer_path.clone(),
        0,
        &prepared,
        &rows,
        capacity,
        &mut prev,
    );

    let draw_entity = existing_draws(&world, instancer)
        .into_values()
        .next()
        .expect("single chunk draw spawned");
    let initial_chunk = world
        .get::<UsdInstancedDraw>(draw_entity)
        .unwrap()
        .chunk
        .clone();
    assert_eq!(initial_chunk.logical_ids, vec![1, 3, 2, 4]);

    // 2. Translate instance 1 far outside prior global bounds (0 -> 5000) and re-prepare.
    // Single-chunk fast path preserves permutation and chunk ID so dirty-range upload hits only row 0.
    let mut animated_rows = vec![
        PackedRow {
            logical_id: 1,
            transform: GpuInstance::new(Vec3::new(5000.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 2,
            transform: GpuInstance::new(Vec3::new(1000.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 3,
            transform: GpuInstance::new(Vec3::new(1.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 4,
            transform: GpuInstance::new(Vec3::new(1001.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
    ];
    let orders_after_first = previous_prototype_orders(&world, instancer, capacity);
    let (animated_outcome, animated_spatial) = order_rows_for_prototype(
        &mut animated_rows,
        orders_after_first.get(&0).map(Vec::as_slice),
        capacity,
        sphere,
        Some(&initial_spatial),
    );
    assert_eq!(animated_outcome, SpatialOrderOutcome::Preserved);
    let mut prev = existing_draws(&world, instancer);
    reconcile_draws(
        &mut world,
        instancer,
        instancer_path.clone(),
        0,
        &prepared,
        &animated_rows,
        capacity,
        &mut prev,
    );

    let animated_chunk = world
        .get::<UsdInstancedDraw>(draw_entity)
        .unwrap()
        .chunk
        .clone();
    assert_eq!(animated_chunk.id, initial_chunk.id);
    assert_eq!(animated_chunk.logical_ids, vec![1, 3, 2, 4]);
    assert_eq!(
        coalesced_dirty_ranges(&initial_chunk.instances, &animated_chunk.instances, 8),
        vec![0..1]
    );

    // 3. Structural addition of logical_id=5 re-runs Morton spatial ordering and allocates a new chunk.
    animated_rows.push(PackedRow {
        logical_id: 5,
        transform: GpuInstance::new(Vec3::new(2.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        enabled: 1,
    });
    let orders_before_add = previous_prototype_orders(&world, instancer, capacity);
    let (structural_outcome, _) = order_rows_for_prototype(
        &mut animated_rows,
        orders_before_add.get(&0).map(Vec::as_slice),
        capacity,
        sphere,
        Some(&animated_spatial),
    );
    assert_eq!(structural_outcome, SpatialOrderOutcome::InitialOrStructural);
    let mut prev = existing_draws(&world, instancer);
    reconcile_draws(
        &mut world,
        instancer,
        instancer_path,
        0,
        &prepared,
        &animated_rows,
        capacity,
        &mut prev,
    );
    let resized_chunk = world
        .get::<UsdInstancedDraw>(draw_entity)
        .unwrap()
        .chunk
        .clone();
    assert_ne!(resized_chunk.id, initial_chunk.id);
    // After spatial re-sort, logical_id=1 at x=5000 sorts last while (3, 5) cluster near x=1..2.
    assert_eq!(resized_chunk.logical_ids.last(), Some(&1));
}

#[test]
fn spatial_metrics_are_invariant_to_rigid_translation_and_uniform_scaling() {
    use super::super::{GpuInstance, PackedRow};
    use bevy::math::{Quat, Vec3, Vec4};

    let capacity = 8usize;
    let base_sphere = Vec4::new(0.0, 0.0, 0.0, 1.0);
    let mut base_rows = Vec::new();
    for cluster in 0..4usize {
        let origin = Vec3::new((cluster as f32) * 100.0, (cluster % 2) as f32 * 50.0, 0.0);
        for i in 0..capacity {
            let offset = Vec3::new((i % 4) as f32 * 2.0, (i / 4) as f32 * 2.0, 0.0);
            base_rows.push(PackedRow {
                logical_id: (cluster * capacity + i) as i64,
                transform: GpuInstance::new(origin + offset, Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            });
        }
    }
    let (_, base_state) =
        order_rows_for_prototype(&mut base_rows, None, capacity, base_sphere, None);
    let base_metrics = compute_spatial_metrics(&base_rows, capacity, base_sphere);

    // Rigid translation by a large world offset preserves normalized SAH & overlap exactly.
    let shift = Vec3::new(12_345.0, -6_789.0, 4_321.0);
    let mut translated_rows = base_rows.clone();
    for row in &mut translated_rows {
        let p = Vec3::from_array(row.transform.translation) + shift;
        row.transform = GpuInstance::new(p, Quat::IDENTITY, Vec3::ONE);
    }
    let translated_metrics = compute_spatial_metrics(&translated_rows, capacity, base_sphere);
    assert!((base_metrics.sah_ratio - translated_metrics.sah_ratio).abs() < 1e-6);
    assert!((base_metrics.overlap_ratio - translated_metrics.overlap_ratio).abs() < 1e-6);
    let (outcome_translate, state_after_translate) = rebalance_ordered_rows(
        &mut translated_rows,
        capacity,
        base_sphere,
        Some(&base_state),
    );
    assert_eq!(outcome_translate, SpatialOrderOutcome::Preserved);

    // Uniform scaling of translations and instance scales preserves normalized SAH & overlap too.
    let scale_factor = 37.5f32;
    let mut scaled_rows = base_rows.clone();
    for row in &mut scaled_rows {
        let p = Vec3::from_array(row.transform.translation) * scale_factor;
        row.transform = GpuInstance::new(p, Quat::IDENTITY, Vec3::splat(scale_factor));
    }
    let scaled_metrics = compute_spatial_metrics(&scaled_rows, capacity, base_sphere);
    assert!((base_metrics.sah_ratio - scaled_metrics.sah_ratio).abs() < 1e-6);
    assert!((base_metrics.overlap_ratio - scaled_metrics.overlap_ratio).abs() < 1e-6);
    let (outcome_scale, _) = rebalance_ordered_rows(
        &mut scaled_rows,
        capacity,
        base_sphere,
        Some(&state_after_translate),
    );
    assert_eq!(outcome_scale, SpatialOrderOutcome::Preserved);
}

#[test]
fn multi_chunk_patch_transforms_heals_outliers_and_preserves_components_and_invariants() {
    use super::super::{
        DrawKey, GpuInstance, GpuPointPicker, PackedRow, PreparedGpuMesh, UsdInstancedDraw,
        UsdInstancedSelectionColor, existing_draws, patch_transforms, reconcile_draws,
    };
    use bevy::asset::{Assets, RenderAssetUsages};
    use bevy::camera::visibility::{RenderLayers, Visibility};
    use bevy::light::NotShadowCaster;
    use bevy::math::{Mat4, Quat, Vec3, Vec4};
    use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
    use bevy::pbr::StandardMaterial;
    use bevy::prelude::{LinearRgba, Transform, World};
    use std::collections::BTreeMap;

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<GpuPointPicker>();

    let mut triangle = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    triangle.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    triangle.insert_indices(Indices::U32(vec![0, 1, 2]));
    let mesh_a = world.resource_mut::<Assets<Mesh>>().add(triangle.clone());
    let mesh_b = world.resource_mut::<Assets<Mesh>>().add(triangle.clone());
    let mat_handle = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let prepared = vec![
        PreparedGpuMesh::new(mesh_a, &triangle, mat_handle.clone(), Mat4::IDENTITY)
            .expect("part 0 prepares"),
        PreparedGpuMesh::new(
            mesh_b,
            &triangle,
            mat_handle,
            Mat4::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        )
        .expect("part 1 prepares"),
    ];

    let instancer = world.spawn(Transform::IDENTITY).id();
    let instancer_path: Arc<str> = Arc::from("/World/MultiChunk");
    let capacity = 16usize;
    let sphere = Vec4::new(0.5, 0.5, 0.0, 1.5);

    // 4 well-separated clusters (64 instances total, 16 per chunk).
    let cluster_centers = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(200.0, 0.0, 0.0),
        Vec3::new(400.0, 0.0, 0.0),
        Vec3::new(600.0, 0.0, 0.0),
    ];
    let mut rows = Vec::with_capacity(64);
    for (cluster_idx, &origin) in cluster_centers.iter().enumerate() {
        for slot in 0..capacity {
            let offset = Vec3::new((slot % 4) as f32 * 2.0, (slot / 4) as f32 * 2.0, 0.0);
            rows.push(PackedRow {
                logical_id: (cluster_idx * capacity + slot) as i64,
                transform: GpuInstance::new(origin + offset, Quat::IDENTITY, Vec3::ONE),
                enabled: u32::from(slot != 15), // keep one disabled row per chunk to verify enabled invariance
            });
        }
    }

    let (_, initial_proto_state) =
        order_rows_for_prototype(&mut rows, None, capacity, sphere, None);
    let mut spatial_component = PrototypeSpatialState::default();
    spatial_component.set_prototype(0, initial_proto_state);
    world.entity_mut(instancer).insert(spatial_component);

    let mut prev = existing_draws(&world, instancer);
    reconcile_draws(
        &mut world,
        instancer,
        instancer_path,
        0,
        &prepared,
        &rows,
        capacity,
        &mut prev,
    );

    // Attach presentation/visibility/shadow/layer components to every draw entity.
    let initial_draws = existing_draws(&world, instancer);
    assert_eq!(initial_draws.len(), 8); // 4 chunks * 2 parts
    for &entity in initial_draws.values() {
        world.entity_mut(entity).insert((
            UsdInstancedSelectionColor(LinearRgba::new(0.2, 0.6, 1.0, 1.0)),
            Visibility::Inherited,
            RenderLayers::layer(3),
            NotShadowCaster,
        ));
    }

    let chunk_id_for = |world: &World, chunk: usize| -> u64 {
        let key = DrawKey {
            prototype: 0,
            chunk,
            part: 0,
        };
        let entity = existing_draws(world, instancer)[&key];
        world.get::<UsdInstancedDraw>(entity).unwrap().chunk.id
    };
    let chunk_ids_before: Vec<u64> = (0..4).map(|c| chunk_id_for(&world, c)).collect();

    // Identify two enabled rows in chunk 0 and two enabled rows in chunk 3, then swap their positions.
    let chunk0_entity = existing_draws(&world, instancer)[&DrawKey {
        prototype: 0,
        chunk: 0,
        part: 0,
    }];
    let chunk3_entity = existing_draws(&world, instancer)[&DrawKey {
        prototype: 0,
        chunk: 3,
        part: 0,
    }];
    let chunk0_chunk = world
        .get::<UsdInstancedDraw>(chunk0_entity)
        .unwrap()
        .chunk
        .clone();
    let chunk3_chunk = world
        .get::<UsdInstancedDraw>(chunk3_entity)
        .unwrap()
        .chunk
        .clone();
    let chunk0_enabled: Vec<usize> = chunk0_chunk
        .enabled
        .iter()
        .enumerate()
        .filter_map(|(i, &e)| (e != 0).then_some(i))
        .take(2)
        .collect();
    let chunk3_enabled: Vec<usize> = chunk3_chunk
        .enabled
        .iter()
        .enumerate()
        .filter_map(|(i, &e)| (e != 0).then_some(i))
        .take(2)
        .collect();

    let mut changes: HashMap<i64, Transform> = HashMap::default();
    for k in 0..2 {
        let i0 = chunk0_enabled[k];
        let i3 = chunk3_enabled[k];
        let id0 = chunk0_chunk.logical_ids[i0];
        let id3 = chunk3_chunk.logical_ids[i3];
        let pos0 = Vec3::from_array(chunk0_chunk.instances[i0].translation);
        let pos3 = Vec3::from_array(chunk3_chunk.instances[i3].translation);
        changes.insert(id0, Transform::from_translation(pos3));
        changes.insert(id3, Transform::from_translation(pos0));
    }

    // Build expected selection_rows map (logical_id -> Mat4 for part 0) after transform patch.
    let mut expected_part0: BTreeMap<i64, Mat4> = BTreeMap::new();
    for row in &rows {
        if row.enabled == 0 {
            continue;
        }
        let xf = changes.get(&row.logical_id).map_or(row.transform, |t| {
            GpuInstance::new(t.translation, t.rotation, t.scale)
        });
        expected_part0.insert(row.logical_id, xf.selection_matrix());
    }

    patch_transforms(&mut world, instancer, &changes);

    // Chunks 1 & 2 were completely untouched and MUST keep their exact chunk IDs.
    let chunk_ids_after: Vec<u64> = (0..4).map(|c| chunk_id_for(&world, c)).collect();
    assert_eq!(chunk_ids_after[1], chunk_ids_before[1]);
    assert_eq!(chunk_ids_after[2], chunk_ids_before[2]);
    // Chunks 0 & 3 healed via bounded outlier migration -> fresh chunk IDs and tight bounds.
    assert_ne!(chunk_ids_after[0], chunk_ids_before[0]);
    assert_ne!(chunk_ids_after[3], chunk_ids_before[3]);

    // Verify all components, shared Arc<InstanceChunk> across parts, and exact selection_rows/logical_id invariants.
    let after_draws = existing_draws(&world, instancer);
    assert_eq!(after_draws.len(), 8);
    let mut actual_part0: BTreeMap<i64, Mat4> = BTreeMap::new();
    let mut flat_after_rows = Vec::new();
    for chunk_idx in 0..4 {
        let e0 = after_draws[&DrawKey {
            prototype: 0,
            chunk: chunk_idx,
            part: 0,
        }];
        let e1 = after_draws[&DrawKey {
            prototype: 0,
            chunk: chunk_idx,
            part: 1,
        }];
        let d0 = world.get::<UsdInstancedDraw>(e0).unwrap();
        let d1 = world.get::<UsdInstancedDraw>(e1).unwrap();
        assert!(
            Arc::ptr_eq(&d0.chunk, &d1.chunk),
            "parts of chunk {chunk_idx} must share one InstanceChunk"
        );
        for entity in [e0, e1] {
            assert_eq!(
                world.get::<UsdInstancedSelectionColor>(entity),
                Some(&UsdInstancedSelectionColor(LinearRgba::new(
                    0.2, 0.6, 1.0, 1.0
                )))
            );
            assert_eq!(
                world.get::<Visibility>(entity),
                Some(&Visibility::Inherited)
            );
            assert_eq!(
                world.get::<RenderLayers>(entity),
                Some(&RenderLayers::layer(3))
            );
            assert!(world.get::<NotShadowCaster>(entity).is_some());
        }
        for (id, mat) in d0.selection_rows() {
            assert!(actual_part0.insert(id, mat).is_none());
        }
        for slot in 0..d0.instance_count() {
            let lid = d0.logical_id(slot).expect("valid slot");
            flat_after_rows.push(PackedRow {
                logical_id: lid,
                transform: d0.chunk.instances[slot],
                enabled: d0.chunk.enabled[slot],
            });
        }
    }
    assert_eq!(actual_part0, expected_part0);

    let healed_metrics = compute_spatial_metrics(&flat_after_rows, capacity, sphere);
    assert!(
        healed_metrics.overlap_ratio < 1e-6,
        "healed outlier chunks should be cleanly separated (overlap={})",
        healed_metrics.overlap_ratio
    );
}

#[test]
fn patch_transforms_falls_back_safely_when_trailing_chunk_exceeds_first_chunk_capacity() {
    use super::super::{
        DrawKey, GpuInstance, InstanceChunk, InstancedMaterial, PackedRow, UsdInstancedDraw,
        existing_draws, patch_transforms, picking::PickMesh,
    };
    use bevy::asset::{Assets, RenderAssetUsages};
    use bevy::ecs::hierarchy::ChildOf;
    use bevy::math::{Mat4, Quat, Vec3, Vec4};
    use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
    use bevy::pbr::StandardMaterial;
    use bevy::prelude::{Transform, World};

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();

    let mut triangle = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    triangle.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    triangle.insert_indices(Indices::U32(vec![0, 1, 2]));
    let mesh_handle = world.resource_mut::<Assets<Mesh>>().add(triangle.clone());
    let pick_mesh = Arc::new(PickMesh::read(&triangle).expect("pick mesh builds"));
    let instancer = world.spawn(Transform::IDENTITY).id();
    let instancer_path: Arc<str> = Arc::from("/World/OversizedTrailing");
    let sphere = Vec4::new(0.0, 0.0, 0.0, 1.0);

    // Manually construct chunk 0 with 2 rows and trailing chunk 1 with 4 rows (> chunk 0's len).
    let chunk0_rows = [
        PackedRow {
            logical_id: 1,
            transform: GpuInstance::new(Vec3::new(0.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 2,
            transform: GpuInstance::new(Vec3::new(1.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
    ];
    let chunk1_rows = [
        PackedRow {
            logical_id: 3,
            transform: GpuInstance::new(Vec3::new(100.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 4,
            transform: GpuInstance::new(Vec3::new(101.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 5,
            transform: GpuInstance::new(Vec3::new(102.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
        PackedRow {
            logical_id: 6,
            transform: GpuInstance::new(Vec3::new(103.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
            enabled: 1,
        },
    ];
    let (chunk0, bounds0) = InstanceChunk::new(&chunk0_rows, sphere, None);
    let (chunk1, bounds1) = InstanceChunk::new(&chunk1_rows, sphere, None);
    let material = InstancedMaterial::from(&StandardMaterial::default());
    world.spawn((
        UsdInstancedDraw {
            mesh: mesh_handle.clone(),
            part: Mat4::IDENTITY,
            material,
            chunk: chunk0,
            instancer: instancer_path.clone(),
            pick_mesh: pick_mesh.clone(),
            key: DrawKey {
                prototype: 0,
                chunk: 0,
                part: 0,
            },
        },
        bounds0,
        ChildOf(instancer),
    ));
    world.spawn((
        UsdInstancedDraw {
            mesh: mesh_handle,
            part: Mat4::IDENTITY,
            material,
            chunk: chunk1,
            instancer: instancer_path,
            pick_mesh,
            key: DrawKey {
                prototype: 0,
                chunk: 1,
                part: 0,
            },
        },
        bounds1,
        ChildOf(instancer),
    ));

    let mut changes = HashMap::default();
    changes.insert(6, Transform::from_translation(Vec3::new(250.0, 0.0, 0.0)));
    patch_transforms(&mut world, instancer, &changes);

    let draws = existing_draws(&world, instancer);
    let updated = world
        .get::<UsdInstancedDraw>(
            draws[&DrawKey {
                prototype: 0,
                chunk: 1,
                part: 0,
            }],
        )
        .expect("trailing chunk draw survives");
    assert_eq!(updated.chunk.instances[3].translation, [250.0, 0.0, 0.0]);
}

#[test]
fn degenerate_origin_convergence_avoids_recluster_thrashing() {
    use super::super::{GpuInstance, PackedRow};
    use bevy::math::{Quat, Vec3, Vec4};

    let capacity = 16usize;
    let sphere = Vec4::new(0.0, 0.0, 0.0, 1.0);
    let mut rows = Vec::with_capacity(64);
    for cluster in 0..4usize {
        let origin = Vec3::new((cluster as f32) * 100.0, (cluster % 2) as f32 * 50.0, 0.0);
        for i in 0..capacity {
            let offset = Vec3::new((i % 4) as f32 * 2.0, (i / 4) as f32 * 2.0, 0.0);
            rows.push(PackedRow {
                logical_id: (cluster * capacity + i) as i64,
                transform: GpuInstance::new(origin + offset, Quat::IDENTITY, Vec3::ONE),
                enabled: 1,
            });
        }
    }

    let (_, mut state) = order_rows_for_prototype(&mut rows, None, capacity, sphere, None);
    let initial_ids: Vec<i64> = rows.iter().map(|r| r.logical_id).collect();
    let mut rebuilds = 0usize;

    // Collapse all 64 instances monotonically to the exact origin across 20 steps.
    for step in 1..=20 {
        let factor = ((20 - step) as f32) / 20.0;
        for row in &mut rows {
            let p = Vec3::from_array(row.transform.translation) * factor;
            row.transform = GpuInstance::new(p, Quat::IDENTITY, Vec3::ONE);
        }
        let (outcome, next_state) =
            rebalance_ordered_rows(&mut rows, capacity, sphere, Some(&state));
        state = next_state;
        if outcome != SpatialOrderOutcome::Preserved {
            rebuilds += 1;
        }
    }

    assert_eq!(
        rebuilds, 0,
        "degenerate convergence to origin must not thrash"
    );
    let final_ids: Vec<i64> = rows.iter().map(|r| r.logical_id).collect();
    assert_eq!(final_ids, initial_ids);
}

#[test]
fn comparative_spatial_chunk_coherence_measurements_across_motion_regimes() {
    use super::super::shadows::chunk_may_cast;
    use super::super::{
        CullView, DIRTY_UPLOAD_GAP_BYTES, ExtractedDraw, GpuInstance, InstanceChunk,
        InstancedMaterial, PackedRow, picking::PickMesh,
    };
    use crate::route::volume::{VolumeRelation, classify_box};
    use bevy::camera::{PerspectiveProjection, Projection};
    use bevy::math::{Mat4, Quat, Vec3, Vec4};
    use bevy::prelude::{GlobalTransform, Transform};

    const CAPACITY: usize = 16;
    const CHUNKS: usize = 4;
    const TOTAL: usize = CAPACITY * CHUNKS;
    const STEPS: usize = 20;
    const SPHERE: Vec4 = Vec4::new(0.0, 0.0, 0.0, 1.0);

    let build_initial_rows = || -> Vec<PackedRow> {
        let origins = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(200.0, 0.0, 0.0),
            Vec3::new(400.0, 0.0, 0.0),
            Vec3::new(600.0, 0.0, 0.0),
        ];
        let mut rows = Vec::with_capacity(TOTAL);
        for (c, &origin) in origins.iter().enumerate() {
            for slot in 0..CAPACITY {
                let offset = Vec3::new((slot % 4) as f32 * 2.0, (slot / 4) as f32 * 2.0, 0.0);
                rows.push(PackedRow {
                    logical_id: (c * CAPACITY + slot) as i64,
                    transform: GpuInstance::new(origin + offset, Quat::IDENTITY, Vec3::ONE),
                    enabled: 1,
                });
            }
        }
        rows
    };

    // Camera framing only Cluster 0 (around x=0..8) from z=30.
    let cam_tf = Transform::from_xyz(3.0, 3.0, 30.0).looking_at(Vec3::new(3.0, 3.0, 0.0), Vec3::Y);
    let cam_frustum = Projection::Perspective(PerspectiveProjection::default())
        .compute_frustum(&GlobalTransform::from(cam_tf));
    let cam_planes: [Vec4; 6] = cam_frustum.half_spaces.map(|hs| hs.normal_d());

    // Directional shadow cascade covering only Cluster 0 ([-20..30] along X/Y).
    let shadow_planes: [Vec4; 6] = [
        Vec4::new(1.0, 0.0, 0.0, 20.0),
        Vec4::new(-1.0, 0.0, 0.0, 30.0),
        Vec4::new(0.0, 1.0, 0.0, 20.0),
        Vec4::new(0.0, -1.0, 0.0, 30.0),
        Vec4::new(0.0, 0.0, 1.0, 50.0),
        Vec4::new(0.0, 0.0, -1.0, 50.0),
    ];
    let shadow_cull_view = CullView {
        planes: shadow_planes.map(|plane| plane.to_array()),
        camera: [0.0; 4],
        min_pixels: 0.0,
        conservative: 1,
        pad: [0; 2],
    };

    struct SequenceMetrics {
        final_surface_area: f64,
        final_overlap_ratio: f64,
        frustum_surviving_chunks: usize,
        shadow_admitted_chunks: usize,
        chunk_reallocations: usize,
        uploaded_bytes: usize,
        migrations: usize,
        reclusters: usize,
    }

    let simulate = |adaptive: bool,
                    step_positions: &dyn Fn(usize, i64, Vec3) -> Vec3|
     -> SequenceMetrics {
        let mut rows = build_initial_rows();
        let (_, mut state) = order_rows_for_prototype(&mut rows, None, CAPACITY, SPHERE, None);
        let initial_positions: HashMap<i64, Vec3> = rows
            .iter()
            .map(|r| (r.logical_id, Vec3::from_array(r.transform.translation)))
            .collect();

        let mut chunks: Vec<Arc<InstanceChunk>> = rows
            .chunks(CAPACITY)
            .map(|slice| InstanceChunk::new(slice, SPHERE, None).0)
            .collect();
        let mut chunk_reallocations = 0usize;
        let mut uploaded_bytes = 0usize;
        let mut migrations = 0usize;
        let mut reclusters = 0usize;
        let max_gap_instances = DIRTY_UPLOAD_GAP_BYTES / std::mem::size_of::<GpuInstance>();

        for step in 1..=STEPS {
            for row in &mut rows {
                let base_pos = initial_positions[&row.logical_id];
                let next_pos = step_positions(step, row.logical_id, base_pos);
                row.transform = GpuInstance::new(next_pos, Quat::IDENTITY, Vec3::ONE);
            }
            if adaptive {
                let (outcome, next_state) =
                    rebalance_ordered_rows(&mut rows, CAPACITY, SPHERE, Some(&state));
                state = next_state;
                match outcome {
                    SpatialOrderOutcome::MigratedOutliers => migrations += 1,
                    SpatialOrderOutcome::Reclustered => reclusters += 1,
                    _ => {}
                }
            }
            for (c, slice) in rows.chunks(CAPACITY).enumerate() {
                let prev = &chunks[c];
                let (next, _) = InstanceChunk::new(slice, SPHERE, Some(prev));
                if next.id != prev.id {
                    chunk_reallocations += 1;
                    uploaded_bytes += next.instances.len()
                        * (std::mem::size_of::<GpuInstance>() + std::mem::size_of::<u32>());
                } else if !Arc::ptr_eq(&next, prev) {
                    let dirty =
                        coalesced_dirty_ranges(&prev.instances, &next.instances, max_gap_instances);
                    uploaded_bytes += dirty
                        .iter()
                        .map(|r| r.len() * std::mem::size_of::<GpuInstance>())
                        .sum::<usize>();
                }
                chunks[c] = next;
            }
        }

        let final_metrics = compute_spatial_metrics(&rows, CAPACITY, SPHERE);
        let mut frustum_surviving_chunks = 0usize;
        let mut shadow_admitted_chunks = 0usize;
        for chunk in &chunks {
            let bounds = conservative_chunk_bounds(&chunk.instances, &chunk.enabled, SPHERE);
            if classify_box(
                &cam_planes,
                Mat4::IDENTITY,
                bounds.center.into(),
                bounds.half_extents.into(),
            ) != VolumeRelation::Outside
            {
                frustum_surviving_chunks += 1;
            }
            let draw = ExtractedDraw {
                mesh: bevy::asset::AssetId::default(),
                world: Mat4::IDENTITY,
                part: Mat4::IDENTITY,
                material: InstancedMaterial::from(&bevy::pbr::StandardMaterial::default()),
                selection_color: None,
                shadow_caster: true,
                chunk_bounds: Some(bounds),
                render_layers: bevy::camera::visibility::RenderLayers::default(),
                chunk: chunk.clone(),
                instancer: Arc::from("/Test"),
                pick_mesh: Arc::new(
                    PickMesh::read(&{
                        let mut m = bevy::mesh::Mesh::new(
                            bevy::mesh::PrimitiveTopology::TriangleList,
                            bevy::asset::RenderAssetUsages::MAIN_WORLD,
                        );
                        m.insert_attribute(
                            bevy::mesh::Mesh::ATTRIBUTE_POSITION,
                            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                        );
                        m.insert_indices(bevy::mesh::Indices::U32(vec![0, 1, 2]));
                        m
                    })
                    .unwrap(),
                ),
            };
            if chunk_may_cast(&draw, &shadow_cull_view) {
                shadow_admitted_chunks += 1;
            }
        }

        SequenceMetrics {
            final_surface_area: final_metrics.total_surface_area,
            final_overlap_ratio: final_metrics.overlap_ratio,
            frustum_surviving_chunks,
            shadow_admitted_chunks,
            chunk_reallocations,
            uploaded_bytes,
            migrations,
            reclusters,
        }
    };

    // 1. Incremental jitter (small motion within hysteresis band).
    let jitter_fn = |step: usize, id: i64, base: Vec3| -> Vec3 {
        let phase = (step as f32) * 0.25 + (id as f32) * 0.1;
        base + Vec3::new(phase.sin() * 0.25, phase.cos() * 0.25, 0.0)
    };
    let frozen_jitter = simulate(false, &jitter_fn);
    let adaptive_jitter = simulate(true, &jitter_fn);
    assert_eq!(adaptive_jitter.chunk_reallocations, 0);
    assert_eq!(adaptive_jitter.uploaded_bytes, frozen_jitter.uploaded_bytes);

    // 2. Rigid translation across 20 steps.
    let rigid_fn = |step: usize, _id: i64, base: Vec3| -> Vec3 {
        base + Vec3::new((step as f32) * 25.0, (step as f32) * -10.0, 0.0)
    };
    let frozen_rigid = simulate(false, &rigid_fn);
    let adaptive_rigid = simulate(true, &rigid_fn);
    assert_eq!(adaptive_rigid.chunk_reallocations, 0);
    assert_eq!(adaptive_rigid.uploaded_bytes, frozen_rigid.uploaded_bytes);

    // 3. Sparse cross-chunk outliers: 2 rows from cluster 0 swap with 2 rows from cluster 3 on step 1, then small jitter.
    let sparse_fn = |step: usize, id: i64, base: Vec3| -> Vec3 {
        let shifted = match id {
            0 => Vec3::new(600.0, 0.0, 0.0),
            1 => Vec3::new(602.0, 0.0, 0.0),
            48 => Vec3::new(0.0, 0.0, 0.0),
            49 => Vec3::new(2.0, 0.0, 0.0),
            _ => base,
        };
        let jitter = ((step as f32) * 0.2 + (id as f32) * 0.1).sin() * 0.05;
        shifted + Vec3::new(jitter, 0.0, 0.0)
    };
    let frozen_sparse = simulate(false, &sparse_fn);
    let adaptive_sparse = simulate(true, &sparse_fn);
    assert_eq!(adaptive_sparse.migrations, 1);
    assert_eq!(adaptive_sparse.reclusters, 0);
    assert_eq!(
        adaptive_sparse.chunk_reallocations, 2,
        "only the 2 outlier-exchanging chunks should reallocate; static chunks stay untouched"
    );
    assert!(adaptive_sparse.final_surface_area < frozen_sparse.final_surface_area * 0.20);
    assert!(adaptive_sparse.final_overlap_ratio < 0.01);
    assert!(adaptive_sparse.frustum_surviving_chunks < frozen_sparse.frustum_surviving_chunks);
    assert!(adaptive_sparse.shadow_admitted_chunks < frozen_sparse.shadow_admitted_chunks);

    // 4. Broad cluster swap: each chunk distributes across all 4 clusters on step 1, then small jitter.
    let broad_fn = |step: usize, id: i64, base: Vec3| -> Vec3 {
        let cluster = (id as usize) / CAPACITY;
        let slot = (id as usize) % CAPACITY;
        let target_cluster = (cluster + (slot % CHUNKS)) % CHUNKS;
        let delta_x = ((target_cluster as f32) - (cluster as f32)) * 200.0;
        let jitter = ((step as f32) * 0.2 + (id as f32) * 0.1).sin() * 0.05;
        base + Vec3::new(delta_x + jitter, 0.0, 0.0)
    };
    let frozen_broad = simulate(false, &broad_fn);
    let adaptive_broad = simulate(true, &broad_fn);
    assert_eq!(adaptive_broad.reclusters, 1);
    assert_eq!(adaptive_broad.chunk_reallocations, 4);
    assert!(adaptive_broad.final_surface_area < frozen_broad.final_surface_area * 0.15);
    assert!(adaptive_broad.final_overlap_ratio < 0.01);
    assert_eq!(frozen_broad.frustum_surviving_chunks, 4);
    assert_eq!(adaptive_broad.frustum_surviving_chunks, 1);
    assert_eq!(frozen_broad.shadow_admitted_chunks, 4);
    assert_eq!(adaptive_broad.shadow_admitted_chunks, 1);

    // 5. Degenerate convergence to origin across 20 steps: anti-thrash guarantee.
    let converge_fn = |step: usize, _id: i64, base: Vec3| -> Vec3 {
        let factor = ((STEPS - step) as f32) / (STEPS as f32);
        base * factor
    };
    let frozen_converge = simulate(false, &converge_fn);
    let adaptive_converge = simulate(true, &converge_fn);
    assert_eq!(adaptive_converge.chunk_reallocations, 0);
    assert_eq!(adaptive_converge.migrations, 0);
    assert_eq!(adaptive_converge.reclusters, 0);

    for (name, frozen, adaptive) in [
        ("incremental_jitter", &frozen_jitter, &adaptive_jitter),
        ("rigid_translation", &frozen_rigid, &adaptive_rigid),
        ("sparse_outliers", &frozen_sparse, &adaptive_sparse),
        ("broad_cluster_swap", &frozen_broad, &adaptive_broad),
        ("origin_convergence", &frozen_converge, &adaptive_converge),
    ] {
        println!(
            "spatial_chunk_bench regime={name} \
             frozen_sa={:.1} adaptive_sa={:.1} \
             frozen_overlap={:.3} adaptive_overlap={:.3} \
             frozen_frustum={}/4 adaptive_frustum={}/4 \
             frozen_shadow={}/4 adaptive_shadow={}/4 \
             frozen_reallocs={} adaptive_reallocs={} \
             frozen_bytes={} adaptive_bytes={} \
             migrations={} reclusters={}",
            frozen.final_surface_area,
            adaptive.final_surface_area,
            frozen.final_overlap_ratio,
            adaptive.final_overlap_ratio,
            frozen.frustum_surviving_chunks,
            adaptive.frustum_surviving_chunks,
            frozen.shadow_admitted_chunks,
            adaptive.shadow_admitted_chunks,
            frozen.chunk_reallocations,
            adaptive.chunk_reallocations,
            frozen.uploaded_bytes,
            adaptive.uploaded_bytes,
            adaptive.migrations,
            adaptive.reclusters,
        );
    }
}

#[test]
fn non_reciprocal_boundary_outlier_migration_heals_adjacent_chunks_and_spares_static_chunks() {
    use super::super::{GpuInstance, PackedRow};
    use bevy::math::{Quat, Vec3, Vec4};

    let capacity = 16usize;
    let sphere = Vec4::new(0.0, 0.0, 0.0, 0.5);
    let mut rows = Vec::with_capacity(48);
    // Two adjacent continuous segments along X (chunk 0: x in [0..30], chunk 1: x in [32..62])
    // plus one distant static chunk 2 at y = 500.
    for i in 0..32usize {
        rows.push(PackedRow {
            logical_id: i as i64,
            transform: GpuInstance::new(
                Vec3::new((i as f32) * 2.0, 0.0, 0.0),
                Quat::IDENTITY,
                Vec3::ONE,
            ),
            enabled: 1,
        });
    }
    for i in 0..16usize {
        rows.push(PackedRow {
            logical_id: (32 + i) as i64,
            transform: GpuInstance::new(
                Vec3::new((i as f32) * 2.0, 500.0, 0.0),
                Quat::IDENTITY,
                Vec3::ONE,
            ),
            enabled: 1,
        });
    }
    let (_, state) = order_rows_for_prototype(&mut rows, None, capacity, sphere, None);
    let static_chunk_ids_before: Vec<i64> = rows[32..48].iter().map(|row| row.logical_id).collect();

    // Move two rows from the left edge of chunk 0 far into chunk 1 (one-way, non-reciprocal).
    for row in &mut rows[0..2] {
        row.transform = GpuInstance::new(Vec3::new(62.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE);
    }
    let bloated_sa = compute_spatial_metrics(&rows, capacity, sphere).total_surface_area;

    let (outcome, _) = rebalance_ordered_rows(&mut rows, capacity, sphere, Some(&state));
    let healed_sa = compute_spatial_metrics(&rows, capacity, sphere).total_surface_area;
    let static_chunk_ids_after: Vec<i64> = rows[32..48].iter().map(|row| row.logical_id).collect();

    assert_eq!(outcome, SpatialOrderOutcome::MigratedOutliers);
    assert!(healed_sa <= bloated_sa * 0.85);
    assert_eq!(
        static_chunk_ids_after, static_chunk_ids_before,
        "distant static chunk must remain untouched"
    );
}
