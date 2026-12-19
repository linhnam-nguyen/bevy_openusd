use super::*;
use bevy::asset::{AssetApp, AssetPlugin, RenderAssetUsages};
use bevy::mesh::PrimitiveTopology;

fn mesh(positions: Vec<[f32; 3]>) -> Mesh {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh
}

#[test]
fn partial_scan_is_not_a_proof_and_resumes_within_budget() {
    let points = [[-4.0, 0.0, 0.0], [1.0, 2.0, 0.0], [5.0, 0.0, 3.0]];
    let mut budget = 2;
    let Entry::Pending(scan) = Scan::new(points.len()).advance(&points, &mut budget) else {
        panic!("partial bounds must remain pending");
    };
    assert_eq!(budget, 0);
    assert_eq!(scan.next, 2);
    let mut budget = 2;
    let Entry::Qualified((center, half)) = scan.advance(&points, &mut budget) else {
        panic!("complete finite bounds must qualify");
    };
    assert_eq!(budget, 1);
    for point in points.map(Vec3::from_array) {
        assert!(point.cmpge(center - half).all());
        assert!(point.cmple(center + half).all());
    }
}

#[test]
fn missing_invalid_and_pending_have_distinct_lifecycles() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<Mesh>();
    let handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(mesh(vec![[0.0; 3]; 3]));
    let id = handle.id();
    let mut cache = MeshBoundsCache::default();
    cache.prepare(id, None, &mut 1);
    assert!(matches!(cache.entries.get(&id), Some(Entry::Unavailable)));
    assert!(cache.pending.is_empty());
    let valid = mesh(vec![[1.0; 3]; 3]);
    let mut budget = 1;
    cache.prepare(id, Some(&valid), &mut budget);
    assert!(cache.pending_by_asset.contains_key(&id));
    assert!(cache.qualified(id).is_none());
    cache.remove(&id); // Same-handle change discards partial proof.
    let invalid = mesh(vec![[f32::NAN, 0.0, 0.0]; 3]);
    cache.prepare(id, Some(&invalid), &mut 3);
    assert!(matches!(cache.entries.get(&id), Some(Entry::Invalid)));
    cache.prepare(id, Some(&valid), &mut 3);
    assert!(cache.qualified(id).is_none());
    cache.remove(&id);
    cache.prepare(id, Some(&valid), &mut 3);
    let bounds = cache.qualified(id).unwrap();
    assert_eq!(bounds.0, Vec3::ONE);
    // Every consumer reads one immutable completed proof, without more scanning.
    let mut budget = 0;
    cache.prepare(id, Some(&valid), &mut budget);
    assert_eq!(cache.qualified(id), Some(bounds));
    cache.clear();
    assert!(cache.qualified(id).is_none());
}

#[test]
fn nonfinite_vertex_in_later_chunk_never_qualifies() {
    let points = [[0.0; 3], [f32::NAN, 0.0, 0.0]];
    let Entry::Pending(scan) = Scan::new(2).advance(&points, &mut 1) else {
        panic!("first chunk must remain pending");
    };
    assert!(matches!(scan.advance(&points, &mut 1), Entry::Invalid));
}

#[test]
fn shared_users_keep_one_pending_job_and_last_user_retires_it() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<Mesh>();
    let handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(mesh(vec![[0.0; 3]; 3]));
    let id = handle.id();
    let first = app.world_mut().spawn_empty().id();
    let second = app.world_mut().spawn_empty().id();
    let mut cache = MeshBoundsCache::default();
    cache.track(first, Some(id));
    cache.track(second, Some(id));
    assert_eq!(cache.pending.len(), 1);
    let serial = cache.pending_by_asset[&id];
    cache.invalidate(id);
    assert_eq!(cache.pending_by_asset[&id], serial);
    cache.track(first, None);
    assert_eq!(cache.users[&id].len(), 1);
    assert_eq!(cache.pending.len(), 1);
    cache.track(second, None);
    assert!(cache.pending.is_empty());
    assert!(cache.users.is_empty());
    assert!(cache.entries.is_empty());
    assert!(cache.occurrence_assets.is_empty());
}

#[test]
fn two_partial_proofs_rotate_without_restarting() {
    #[derive(Resource)]
    struct Jobs([(Entity, Handle<Mesh>); 2]);
    #[derive(Resource, Default)]
    struct Observed(Vec<[usize; 2]>);
    fn advance(mut sources: MeshBoundsSources, jobs: Res<Jobs>, mut seen: ResMut<Observed>) {
        for (entity, handle) in &jobs.0 {
            sources.track(*entity, Some(handle.id()));
        }
        let mut budget = 2;
        let progress = sources.advance_pending(&mut budget);
        assert_eq!(progress.attempts, 1);
        assert_eq!(budget, 0);
        let offsets =
            jobs.0.each_ref().map(
                |(_, handle)| match sources.cache.entries.get(&handle.id()) {
                    Some(Entry::Pending(scan)) => scan.next,
                    Some(Entry::Qualified(_)) => 4,
                    _ => 0,
                },
            );
        seen.0.push(offsets);
    }
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_resource::<Observed>()
        .add_systems(Update, advance);
    let first = app.world_mut().spawn_empty().id();
    let second = app.world_mut().spawn_empty().id();
    let (a, b) = {
        let mut assets = app.world_mut().resource_mut::<Assets<Mesh>>();
        (
            assets.add(mesh(vec![[0.0; 3]; 4])),
            assets.add(mesh(vec![[1.0; 3]; 4])),
        )
    };
    app.insert_resource(Jobs([(first, a), (second, b)]));
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(
        app.world().resource::<Observed>().0,
        [[2, 0], [2, 2], [4, 2], [4, 4]]
    );
}

#[test]
fn replacing_last_user_cancels_only_its_superseded_scan() {
    let mut assets = Assets::<Mesh>::default();
    let a = assets.add(mesh(vec![[0.0; 3]; 4]));
    let b = assets.add(mesh(vec![[1.0; 3]; 4]));
    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let third = world.spawn_empty().id();
    let mut cache = MeshBoundsCache::default();
    cache.track(first, Some(a.id()));
    cache.track(second, Some(a.id()));
    cache.track(third, Some(b.id()));
    cache.prepare(a.id(), assets.get(&a), &mut 1);
    cache.prepare(b.id(), assets.get(&b), &mut 2);
    let b_serial = cache.pending_by_asset[&b.id()];
    cache.invalidate(a.id());
    assert!(cache.qualified(a.id()).is_none());
    assert!(matches!(cache.entries.get(&b.id()), Some(Entry::Pending(scan)) if scan.next == 2));
    cache.track(first, Some(b.id()));
    cache.track(second, None);
    assert!(!cache.users.contains_key(&a.id()));
    assert!(!cache.pending_by_asset.contains_key(&a.id()));
    assert_eq!(cache.pending_by_asset[&b.id()], b_serial);
    assert_eq!(cache.users[&b.id()].len(), 2);
    assert!(matches!(cache.entries.get(&b.id()), Some(Entry::Pending(scan)) if scan.next == 2));
}
