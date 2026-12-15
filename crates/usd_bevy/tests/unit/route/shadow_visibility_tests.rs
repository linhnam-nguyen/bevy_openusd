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
