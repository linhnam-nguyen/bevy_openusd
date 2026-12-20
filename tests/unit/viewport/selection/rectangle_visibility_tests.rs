use super::super::rectangle_frame::tests::fixture_stamp;
use super::source::tests::fixture_qualification;
use super::*;

fn request(sequence: u64) -> Request {
    Request {
        sequence,
        camera: Entity::PLACEHOLDER,
        clip_from_view: Mat4::IDENTITY,
        world_from_view: Mat4::IDENTITY,
        rectangle: [0.0, 0.0, 1.0, 1.0],
        candidates: Vec::new(),
        occluders: Vec::new(),
        depth: fixture_qualification(),
        frame: Arc::new(fixture_stamp()),
    }
}

#[test]
fn stale_gpu_receipt_does_not_authorize_new_rectangle() {
    let trial = VisibilityTrial {
        enabled: true,
        pending: Arc::new(Mutex::new(None)),
    };
    trial.begin(request(1)).unwrap();
    assert!(!trial.mark_submitted(1));
    trial.mark_qualified(1);
    assert!(trial.mark_submitted(1));
    trial.retain(None);
    trial.begin(request(2)).unwrap();
    trial.finish(1, Ok(Vec::new()));
    assert!(matches!(trial.poll(2), Poll::Pending));
    trial.mark_qualified(2);
    assert!(trial.mark_submitted(2));
    trial.finish(2, Ok(Vec::new()));
    assert!(matches!(trial.poll(2), Poll::Complete(Ok(targets)) if targets.is_empty()));
}

#[test]
fn even_an_empty_success_requires_positive_extraction() {
    let trial = VisibilityTrial {
        enabled: true,
        pending: Arc::new(Mutex::new(None)),
    };
    trial.begin(request(7)).unwrap();
    trial.finish(7, Ok(Vec::new()));
    assert!(matches!(trial.poll(7), Poll::Complete(Err(_))));
    trial.begin(request(8)).unwrap();
    trial.mark_qualified(8);
    trial.finish(8, Ok(Vec::new()));
    assert!(matches!(trial.poll(8), Poll::Complete(Ok(targets)) if targets.is_empty()));
}

#[test]
fn id_replay_includes_every_submitted_occluder_but_keeps_candidate_slots_first() {
    use std::collections::HashSet;
    let mut world = World::new();
    let a = world.spawn_empty().id();
    let b = world.spawn_empty().id();
    let c = world.spawn_empty().id();
    let part = |entity| Part {
        entity,
        mesh: Handle::<Mesh>::default().id(),
        world_from_local: Mat4::IDENTITY,
        vertices: Arc::new(vec![[0.0; 3]; 3]),
        double_sided: false,
    };
    let mut req = request(41);
    req.candidates.push(Candidate {
        anchor: SceneAnchor::active_session("/A"),
        parts: vec![part(a)],
    });
    req.occluders.push(Candidate {
        anchor: SceneAnchor::active_session("/B"),
        parts: vec![part(b), part(c)],
    });
    let pop = HashSet::from([a, b]);
    let groups = render::replay_groups(&req, &pop).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0][0].entity, a);
    assert_eq!(groups[1][0].entity, b);
    assert_eq!(groups[1].len(), 1);
    assert!(render::replay_groups(&req, &HashSet::from([b])).is_none());
    assert_eq!(
        render::replay_groups(&req, &HashSet::from([a]))
            .unwrap()
            .len(),
        1
    );
    let unknown = world.spawn_empty().id();
    assert!(render::replay_groups(&req, &HashSet::from([a, b, unknown])).is_none());
    req.occluders[0].parts.push(part(a));
    assert!(render::replay_groups(&req, &pop).is_none());
}

#[test]
fn reduction_receipt_is_bounded_and_rejects_background_overflow_and_foreign_bits() {
    use super::render::decode_visible_ids;
    let bytes = |words: &[u32]| {
        words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        decode_visible_ids(&bytes(&[0, 0b1010]), 3).unwrap(),
        vec![0, 2]
    );
    assert_eq!(
        decode_visible_ids(&bytes(&[0, 1 << 31, 1]), 32).unwrap(),
        vec![30, 31]
    );
    assert!(decode_visible_ids(&bytes(&[0, 1]), 3).is_err());
    assert!(decode_visible_ids(&bytes(&[1, 2]), 3).is_err());
    assert!(decode_visible_ids(&bytes(&[0, 16]), 3).is_err());
    assert!(decode_visible_ids(&bytes(&[0]), 3).is_err());
    assert!(decode_visible_ids(&bytes(&[0, 0]), 0).is_err());
    assert!(decode_visible_ids(&bytes(&[0; 10]), 257).is_err());
}

#[test]
fn nonempty_candidate_receipts_require_submission_and_exact_unique_membership() {
    let trial = VisibilityTrial {
        enabled: true,
        pending: Arc::new(Mutex::new(None)),
    };
    let a = SceneAnchor::active_session("/A");
    let b = SceneAnchor::active_session("/B");
    let foreign = SceneAnchor::active_session("/Foreign");
    let make = |sequence| {
        let mut req = request(sequence);
        req.candidates = vec![a.clone(), b.clone()]
            .into_iter()
            .map(|anchor| Candidate {
                anchor,
                parts: Vec::new(),
            })
            .collect();
        req
    };
    trial.begin(make(10)).unwrap();
    trial.mark_qualified(10);
    trial.finish(10, Ok(Vec::new()));
    assert!(matches!(trial.poll(10), Poll::Complete(Err(_))));
    for (sequence, targets) in [(11, vec![foreign]), (12, vec![a.clone(), a.clone()])] {
        trial.begin(make(sequence)).unwrap();
        trial.mark_qualified(sequence);
        assert!(trial.mark_submitted(sequence));
        trial.finish(sequence, Ok(targets));
        assert!(matches!(trial.poll(sequence), Poll::Complete(Err(_))));
    }
    trial.begin(make(13)).unwrap();
    trial.mark_qualified(13);
    assert!(trial.mark_submitted(13));
    trial.finish(13, Ok(vec![a.clone()]));
    assert!(matches!(trial.poll(13), Poll::Complete(Ok(targets)) if targets == vec![a]));
}

#[test]
fn pending_request_is_immutable_and_requires_positive_extraction() {
    let trial = VisibilityTrial {
        enabled: true,
        pending: Arc::new(Mutex::new(None)),
    };
    trial.begin(request(1)).unwrap();
    let before = trial.pending_request(1).unwrap();
    assert!(trial.qualified_request().is_none());
    assert!(trial.begin(request(1)).is_err());
    assert!(matches!(trial.poll(1), Poll::Pending));
    let after = trial.pending_request(1).unwrap();
    assert!(Arc::ptr_eq(&before, &after));
    trial.mark_qualified(1);
    assert!(trial.qualified_request().is_some());
    trial.finish(1, Err("Changed occluder".into()));
    assert!(trial.qualified_request().is_none());
    assert!(matches!(trial.poll(1), Poll::Complete(Err(_))));
}

#[test]
fn every_candidate_part_requires_positive_opaque_population_membership() {
    use std::collections::HashSet;
    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let part = |entity| Part {
        entity,
        mesh: Handle::<Mesh>::default().id(),
        world_from_local: Mat4::IDENTITY,
        vertices: Arc::new(Vec::new()),
        double_sided: false,
    };
    let mut request = request(1);
    request.candidates.push(Candidate {
        anchor: SceneAnchor::active_session("/World/MultiPart"),
        parts: vec![part(first), part(second)],
    });
    assert!(!render::candidate_parts_covered(
        &request,
        &HashSet::from([first])
    ));
    assert!(render::candidate_parts_covered(
        &request,
        &HashSet::from([first, second])
    ));
}

#[test]
fn absent_actual_draw_receipt_cannot_authorize_equal_depth_replay() {
    use bevy::pbr::OpaqueDirectDrawWitness;
    use std::collections::HashSet;
    let mut world = World::new();
    let view = world.spawn_empty().id();
    let entity = world.spawn_empty().id();
    let witness = OpaqueDirectDrawWitness::default();
    assert!(witness.arm(view, 1, HashSet::from([entity])));
    assert!(!witness.take_complete(view, 1));
    assert!(!witness.take_complete(view, 1));
    assert!(witness.arm(view, 2, HashSet::new()));
    assert!(!witness.take_complete(view, 1));
    assert!(witness.arm(view, 3, HashSet::from([entity])));
    witness.disarm();
    assert!(!witness.take_complete(view, 3));
}

#[test]
fn capability_resolution_enables_by_default_and_honors_disable_override() {
    assert!(resolve_visibility_enabled(true, false));
    assert!(!resolve_visibility_enabled(true, true));
    assert!(!resolve_visibility_enabled(false, false));
    assert!(!resolve_visibility_enabled(false, true));
}

#[test]
fn headless_plugin_without_render_app_reports_unavailable_without_panic() {
    let mut app = App::new();
    app.add_plugins(RectangleVisibilityPlugin);
    let trial = app.world().resource::<VisibilityTrial>();
    assert!(!trial.enabled());
    let err = trial
        .begin(request(1))
        .expect_err("headless build must reject visible-only requests");
    assert_eq!(err, UNAVAILABLE_REASON);
}

#[test]
fn plugin_with_render_app_enables_visible_only_by_default() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()));
    app.init_asset::<Shader>();
    let mut render_app = bevy::app::SubApp::new();
    render_app.init_schedule(ExtractSchedule);
    render_app.init_schedule(Render);
    render_app.init_schedule(Core3d);
    app.insert_sub_app(RenderApp, render_app);

    app.add_plugins(RectangleVisibilityPlugin);

    let trial = app.world().resource::<VisibilityTrial>();
    assert!(
        trial.enabled(),
        "visible-only replay must be enabled by default when RenderApp is present"
    );
    let render_world = app.sub_app(RenderApp).world();
    assert!(render_world.contains_resource::<VisibilityTrial>());
    assert!(render_world.contains_resource::<bevy::pbr::OpaqueDirectDrawWitness>());
}
