use super::*;

#[test]
fn shared_fallback_preserves_enabled_off_camera_casters() {
    // Rows 0 and 3 may be outside the camera but still cast into a cascade.
    // The logical source mask, not a camera list, determines eligibility.
    assert_eq!(enabled_indices(&[1, 0, 0, 1]), vec![0, 3]);
    assert!(enabled_indices(&[0, 0]).is_empty());
}

#[test]
fn different_light_views_do_not_share_compaction_key() {
    let entity = MainEntity::from(Entity::from_raw_u32(1).unwrap());
    let first = RetainedViewEntity::new(entity, None, 0);
    let second = RetainedViewEntity::new(entity, None, 1);
    assert!(
        ShadowChunkKey {
            view: Some(first),
            chunk: 3
        } != ShadowChunkKey {
            view: Some(second),
            chunk: 3
        }
    );
    assert!(
        ShadowChunkKey {
            view: Some(first),
            chunk: 3
        } != ShadowChunkKey {
            view: None,
            chunk: 3
        }
    );
}

#[test]
fn binding_identity_tracks_each_allocation_independently() {
    let initial = ShadowBindingIdentity {
        source: 1,
        visible: 2,
        uniform: 3,
    };
    assert_eq!(
        initial,
        ShadowBindingIdentity {
            source: 1,
            visible: 2,
            uniform: 3
        }
    );
    assert_ne!(
        initial,
        ShadowBindingIdentity {
            source: 4,
            ..initial
        }
    );
    assert_ne!(
        initial,
        ShadowBindingIdentity {
            visible: 4,
            ..initial
        }
    );
    assert_ne!(
        initial,
        ShadowBindingIdentity {
            uniform: 4,
            ..initial
        }
    );
}

#[test]
fn morton_spatial_ordering_groups_nearby_instances_into_tight_chunks() {
    use super::super::spatial_chunks::{conservative_chunk_bounds, order_rows_spatially};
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
    use super::super::spatial_chunks::conservative_chunk_bounds;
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
    use super::super::spatial_chunks::coalesced_dirty_ranges;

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
    use super::super::spatial_chunks::{IndexedDrawArgs, checked_indirect_args};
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
    use super::super::spatial_chunks::order_rows_spatially;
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
    use super::super::spatial_chunks::coalesced_dirty_ranges;
    use super::super::{
        GpuInstance, PackedRow, PreparedGpuMesh, UsdInstancedDraw, existing_draws,
        order_rows_for_prototype, previous_prototype_orders, reconcile_draws,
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
    order_rows_for_prototype(&mut rows, initial_orders.get(&0).map(Vec::as_slice));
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
    // Permutation and chunk ID must be preserved so dirty-range upload hits only row 0.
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
    order_rows_for_prototype(
        &mut animated_rows,
        orders_after_first.get(&0).map(Vec::as_slice),
    );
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
    order_rows_for_prototype(
        &mut animated_rows,
        orders_before_add.get(&0).map(Vec::as_slice),
    );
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
