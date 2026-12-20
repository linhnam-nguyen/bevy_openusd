use super::LateOcclusionDispatchWitness;
use bevy_ecs::entity::Entity;
use bevy_render::sync_world::MainEntity;
use bevy_render::view::RetainedViewEntity;

#[test]
fn healthy_record_deduplicates_and_clear_resets() {
    let view_a = RetainedViewEntity::new(MainEntity::from(Entity::from_bits(1)), None, 0);
    let view_b = RetainedViewEntity::new(MainEntity::from(Entity::from_bits(2)), None, 0);

    let witness = LateOcclusionDispatchWitness::default();
    assert_eq!(witness.was_encoded(&view_a), Some(false));
    assert_eq!(witness.was_encoded(&view_b), Some(false));

    witness.record(view_a);
    witness.record(view_a);
    assert_eq!(witness.was_encoded(&view_a), Some(true));
    assert_eq!(witness.was_encoded(&view_b), Some(false));
    assert_eq!(
        witness.0.lock().expect("healthy witness lock").len(),
        1,
        "duplicate record for the same view must not duplicate entries"
    );

    witness.clear();
    assert_eq!(witness.was_encoded(&view_a), Some(false));

    witness.record(view_b);
    assert_eq!(witness.was_encoded(&view_a), Some(false));
    assert_eq!(witness.was_encoded(&view_b), Some(true));

    witness.clear();
    assert_eq!(witness.was_encoded(&view_b), Some(false));
}

#[test]
fn poisoned_mutex_reports_none_and_does_not_recover_or_panic() {
    let view_a = RetainedViewEntity::new(MainEntity::from(Entity::from_bits(1)), None, 0);
    let view_b = RetainedViewEntity::new(MainEntity::from(Entity::from_bits(2)), None, 0);

    for record_before_poison in [false, true] {
        let witness = LateOcclusionDispatchWitness::default();
        if record_before_poison {
            witness.record(view_a);
            assert_eq!(witness.was_encoded(&view_a), Some(true));
        }

        std::thread::scope(|scope| {
            let joined = scope
                .spawn(|| {
                    let _guard = witness.0.lock().expect("lock before poison");
                    panic!("intentional mutex poison for witness test");
                })
                .join();
            assert!(
                joined.is_err(),
                "scoped poison setup thread must terminate with a panic"
            );
        });

        assert_eq!(witness.was_encoded(&view_a), None);
        assert_eq!(witness.was_encoded(&view_b), None);

        witness.clear();
        witness.record(view_a);
        assert_eq!(witness.was_encoded(&view_a), None);
        assert_eq!(witness.was_encoded(&view_b), None);
    }
}
