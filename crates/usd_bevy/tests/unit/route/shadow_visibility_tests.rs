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
