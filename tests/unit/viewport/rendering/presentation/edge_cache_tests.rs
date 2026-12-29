use std::f32::consts::{PI, TAU};

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, PrimitiveTopology};
use viewport_protocol::RendererConfiguration;

use super::grouped_outline::GroupedEdgeOutline;
use super::*;

fn triangle_mesh() -> Mesh {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
    mesh
}

fn quad_mesh() -> Mesh {
    let mut quad = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    quad.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ],
    );
    quad.insert_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]));
    quad
}

fn smooth_closed_sphere_mesh() -> Mesh {
    let stacks = 12usize;
    let slices = 24usize;
    let mut positions = Vec::with_capacity(2 + (stacks - 1) * slices);
    positions.push([0.0, 1.0, 0.0]);
    for r in 1..stacks {
        let phi = PI * (r as f32) / (stacks as f32);
        let sin_phi = phi.sin();
        let cos_phi = phi.cos();
        for s in 0..slices {
            let theta = TAU * (s as f32) / (slices as f32);
            positions.push([sin_phi * theta.cos(), cos_phi, sin_phi * theta.sin()]);
        }
    }
    let south = positions.len() as u32;
    positions.push([0.0, -1.0, 0.0]);

    let ring = |r: usize, s: usize| -> u32 { (1 + r * slices + (s % slices)) as u32 };
    let mut indices = Vec::new();
    for s in 0..slices {
        indices.extend_from_slice(&[0, ring(0, s + 1), ring(0, s)]);
    }
    for r in 0..(stacks - 2) {
        for s in 0..slices {
            let a0 = ring(r, s);
            let a1 = ring(r, s + 1);
            let b0 = ring(r + 1, s);
            let b1 = ring(r + 1, s + 1);
            indices.extend_from_slice(&[a0, a1, b0, a1, b1, b0]);
        }
    }
    let last_ring = stacks - 2;
    for s in 0..slices {
        indices.extend_from_slice(&[south, ring(last_ring, s), ring(last_ring, s + 1)]);
    }

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

fn edge_child(world: &World, source: Entity) -> Option<Entity> {
    world
        .get::<Children>(source)?
        .iter()
        .find(|child| world.get::<EdgeOverlay>(*child).is_some())
}

fn insert_edge_overlay_materials(app: &mut App) -> EdgeOverlayMaterial {
    use bevy::ecs::system::RunSystemOnce;

    app.world_mut()
        .run_system_once(init_edge_overlay_material)
        .expect("init_edge_overlay_material system must run cleanly");
    app.world().resource::<EdgeOverlayMaterial>().clone()
}

fn edge_cache_with_budget(max_segments: usize) -> EdgeOverlayCache {
    let mut cache = EdgeOverlayCache::default();
    cache.budget = feature_edges::EdgeSegmentBudget::new(max_segments, 0.75, 0.05);
    cache
}

fn is_edge_visible(world: &World, source: Entity) -> bool {
    edge_child(world, source).is_some_and(|child| {
        world
            .get::<Visibility>(child)
            .is_some_and(|vis| *vis != Visibility::Hidden)
    })
}

fn cube_mesh(size: f32) -> Mesh {
    let half = size * 0.5;
    let faces: [[[f32; 3]; 4]; 6] = [
        [
            [-half, -half, half],
            [half, -half, half],
            [half, half, half],
            [-half, half, half],
        ],
        [
            [half, -half, -half],
            [-half, -half, -half],
            [-half, half, -half],
            [half, half, -half],
        ],
        [
            [half, -half, half],
            [half, -half, -half],
            [half, half, -half],
            [half, half, half],
        ],
        [
            [-half, -half, -half],
            [-half, -half, half],
            [-half, half, half],
            [-half, half, -half],
        ],
        [
            [-half, half, half],
            [half, half, half],
            [half, half, -half],
            [-half, half, -half],
        ],
        [
            [-half, -half, -half],
            [half, -half, -half],
            [half, -half, half],
            [-half, -half, half],
        ],
    ];
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    for (idx, corners) in faces.into_iter().enumerate() {
        let base = (idx * 4) as u32;
        positions.extend_from_slice(&corners);
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

#[derive(Resource, Default)]
struct ChangedOverlayMeshes(Vec<Entity>);

fn record_changed_overlay_meshes(
    mut recorded: ResMut<ChangedOverlayMeshes>,
    changed: Query<Entity, (With<EdgeOverlay>, Changed<Mesh3d>)>,
) {
    recorded.0.clear();
    recorded.0.extend(&changed);
}

#[test]
fn closed_smooth_sphere_negative_extraction_is_cached_across_repeated_hover_changes() {
    let mut cache = EdgeOverlayCache::default();
    cache.budget = feature_edges::EdgeSegmentBudget::new(3, 0.75, 0.05);

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // Tight budget forces hover changes to run budget reallocation.
        .insert_resource(cache)
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<HoveredTarget>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let sphere_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(smooth_closed_sphere_mesh());
    let sphere_id = sphere_handle.id();
    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());

    let sphere_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/SmoothSphere"),
            Mesh3d(sphere_handle.clone()),
        ))
        .id();
    let _tri_a = app
        .world_mut()
        .spawn((UsdPrimRef::new("/TriA"), Mesh3d(tri_handle.clone())))
        .id();
    let _tri_b = app
        .world_mut()
        .spawn((UsdPrimRef::new("/TriB"), Mesh3d(tri_handle)))
        .id();

    // Frame 1: extracts sphere (negative -> cached as Some(None)) and shared triangle once.
    app.update();
    assert_eq!(edge_child(app.world(), sphere_entity), None);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
    assert!(matches!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .get(&sphere_id),
        Some(None)
    ));

    // Repeated hover switches must retain the negative cache entry and never rebuild.
    for path in ["/TriA", "/TriB", "/SmoothSphere", "/TriA", "/TriB"] {
        app.world_mut().resource_mut::<HoveredTarget>().anchor =
            Some(viewport_protocol::SceneAnchor::active_session(path));
        app.update();
        assert!(matches!(
            app.world()
                .resource::<EdgeOverlayCache>()
                .meshes
                .get(&sphere_id),
            Some(None)
        ));
        assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
    }

    // Direct negative-cache short-circuit proof: replace the mesh under sphere_id
    // with a triangle (which would produce 3 edges if extracted) and invoke
    // edge_mesh_handle directly without flushing AssetEvent::Modified.
    *app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .get_mut(&sphere_handle)
        .expect("sphere asset exists") = triangle_mesh();

    let mut cache = app
        .world_mut()
        .remove_resource::<EdgeOverlayCache>()
        .expect("cache resource present");
    let mut stats = app
        .world_mut()
        .remove_resource::<EdgeOverlayStats>()
        .expect("stats resource present");
    let result = {
        let mut mesh_assets = app.world_mut().resource_mut::<Assets<Mesh>>();
        edge_mesh_handle(
            sphere_id,
            EdgeCacheVariant::Feature {
                crease_angle_deg: 30,
            },
            &mut mesh_assets,
            &mut cache,
            &mut stats,
        )
    };
    assert!(result.is_none());
    assert_eq!(stats.mesh_builds, 1);
}

#[test]
fn in_place_mesh_asset_mutation_invalidates_cached_edge_mesh() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Mutable"), Mesh3d(mesh_handle.clone())))
        .id();

    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 3);
    let overlay = edge_child(app.world(), source).expect("overlay spawned");
    let initial_edge_id = app.world().get::<Mesh3d>(overlay).unwrap().0.id();

    // Mutate the source Mesh asset in place under the same AssetId<Mesh>.
    *app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .get_mut(&mesh_handle)
        .expect("source mesh exists") = quad_mesh();

    // First update flushes AssetPlugin's PostUpdate AssetEvent::Modified and AssetChanged;
    // second update runs sync_edge_overlays observing the invalidation and rebuilding.
    app.update();
    app.update();

    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 2);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 4);
    let updated_edge_id = app.world().get::<Mesh3d>(overlay).unwrap().0.id();
    assert_ne!(updated_edge_id, initial_edge_id);
}

#[test]
fn shared_mesh_removal_and_retargeting_keep_sibling_cache_warm_until_last_consumer_leaves() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<ChangedOverlayMeshes>()
        .add_systems(
            Update,
            (sync_edge_overlays, record_changed_overlay_meshes).chain(),
        );
    insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let tri_id = tri_handle.id();
    let quad_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let quad_id = quad_handle.id();

    let entity_a = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Shared/A"), Mesh3d(tri_handle.clone())))
        .id();
    let entity_b = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Shared/B"), Mesh3d(tri_handle.clone())))
        .id();
    let entity_c = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Shared/C"), Mesh3d(tri_handle)))
        .id();

    // Frame 1: shared triangle extracted exactly once for all three occurrences.
    app.update();
    let overlay_b = edge_child(app.world(), entity_b).expect("overlay B spawned");
    let overlay_c = edge_child(app.world(), entity_c).expect("overlay C spawned");
    let initial_edge_id = app.world().get::<Mesh3d>(overlay_c).unwrap().0.id();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&tri_id),
        Some(&3)
    );

    // Frame 2: steady frame clears Changed<Mesh3d> on all overlays.
    app.update();
    assert!(app.world().resource::<ChangedOverlayMeshes>().0.is_empty());

    // Frame 3: despawn occurrence A completely; B and C still share `tri_id`, so
    // zero re-extraction and zero GPU mesh re-upload occur on sibling overlays.
    app.world_mut().despawn(entity_a);
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&tri_id),
        Some(&2)
    );
    assert!(app.world().resource::<ChangedOverlayMeshes>().0.is_empty());
    assert_eq!(
        app.world().get::<Mesh3d>(overlay_c).unwrap().0.id(),
        initial_edge_id
    );

    // Frame 4: retarget occurrence B to `quad_handle`; C still references `tri_id`,
    // so `tri_id` stays cached (refcount 1), only `quad_handle` is built, and C is untouched.
    app.world_mut()
        .entity_mut(entity_b)
        .insert(Mesh3d(quad_handle));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 2);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 2);
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&tri_id),
        Some(&1)
    );
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&quad_id),
        Some(&1)
    );
    let changed = &app.world().resource::<ChangedOverlayMeshes>().0;
    assert_eq!(changed, &vec![overlay_b]);
    assert!(!changed.contains(&overlay_c));
    assert_eq!(
        app.world().get::<Mesh3d>(overlay_c).unwrap().0.id(),
        initial_edge_id
    );

    // Frame 5: remove Mesh3d from occurrence C (the last consumer of `tri_id`);
    // `tri_id` must now be evicted while `quad_id` stays cached.
    app.world_mut().entity_mut(entity_c).remove::<Mesh3d>();
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 2);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .contains_key(&tri_id)
    );
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .contains_key(&tri_id)
    );
    assert!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .contains_key(&quad_id)
    );
}

#[test]
fn shared_negative_cache_entry_survives_sibling_despawn_and_evicts_on_last_consumer() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let sphere_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(smooth_closed_sphere_mesh());
    let sphere_id = sphere_handle.id();

    let first = app
        .world_mut()
        .spawn((UsdPrimRef::new("/SphereA"), Mesh3d(sphere_handle.clone())))
        .id();
    let second = app
        .world_mut()
        .spawn((UsdPrimRef::new("/SphereB"), Mesh3d(sphere_handle)))
        .id();

    app.update();
    assert!(matches!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .get(&sphere_id),
        Some(None)
    ));
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&sphere_id),
        Some(&2)
    );

    // Despawning the first smooth sphere keeps the negative entry cached for the second.
    app.world_mut().despawn(first);
    app.update();
    assert!(matches!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .get(&sphere_id),
        Some(None)
    ));
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&sphere_id),
        Some(&1)
    );

    // Despawning the last consumer evicts the negative entry cleanly.
    app.world_mut().despawn(second);
    app.update();
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .contains_key(&sphere_id)
    );
    assert!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .is_empty()
    );
}

#[test]
fn losing_usd_marker_without_removing_mesh_reconciles_consumer_and_despawns_overlay() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<HoveredTarget>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let tri_id = tri_handle.id();
    let entity = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Transient"), Mesh3d(tri_handle)))
        .id();

    app.update();
    let overlay = edge_child(app.world(), entity).expect("overlay spawned");
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);

    // Remove UsdPrimRef while keeping Mesh3d and trigger a full pass via hover change.
    app.world_mut().entity_mut(entity).remove::<UsdPrimRef>();
    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(viewport_protocol::SceneAnchor::active_session("/Other"));
    app.update();

    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .meshes
            .contains_key(&tri_id)
    );
    assert!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .is_empty()
    );
    assert!(app.world().get_entity(overlay).is_err());
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 0);
}

#[test]
fn shared_mesh_asset_mutation_reextracts_once_and_preserves_consumer_count() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let shared_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let shared_id = shared_handle.id();

    let first = app
        .world_mut()
        .spawn((UsdPrimRef::new("/SharedA"), Mesh3d(shared_handle.clone())))
        .id();
    let second = app
        .world_mut()
        .spawn((UsdPrimRef::new("/SharedB"), Mesh3d(shared_handle.clone())))
        .id();

    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);

    *app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .get_mut(&shared_handle)
        .expect("shared mesh exists") = quad_mesh();

    app.update();
    app.update();

    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 2);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 8);
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .mesh_consumers
            .get(&shared_id),
        Some(&2)
    );
    let first_edge = app
        .world()
        .get::<Mesh3d>(edge_child(app.world(), first).unwrap())
        .unwrap()
        .0
        .id();
    let second_edge = app
        .world()
        .get::<Mesh3d>(edge_child(app.world(), second).unwrap())
        .unwrap()
        .0
        .id();
    assert_eq!(first_edge, second_edge);
}

#[test]
fn wireframe_edges_bypass_segment_budget_and_dimming_under_fixed_policy() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: true,
                feature_edges: false,
                quality_policy: viewport_protocol::QualityPolicy::Fixed,
                ..Default::default()
            },
            ..Default::default()
        })
        // Tight budget (3 segments) strictly smaller than the 6 wireframe
        // segments emitted by two triangles: deleting the Fixed bypass must fail.
        .insert_resource(edge_cache_with_budget(3))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);

    let edge_mats = insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let first = app
        .world_mut()
        .spawn((UsdPrimRef::new("/A"), Mesh3d(tri_handle.clone())))
        .id();
    let second = app
        .world_mut()
        .spawn((UsdPrimRef::new("/B"), Mesh3d(tri_handle)))
        .id();

    app.update();

    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(!stats.grouped_outline_fallback);
    assert_eq!(stats.total_segments, 6);
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    let alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&edge_mats.ordinary)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!((alpha - 0.9).abs() < 1e-3);

    // Flipping policy to Adaptive without touching Mesh3d must immediately
    // engage progressive ordinary admission (keeping 1 triangle = 3 segments,
    // without cliff-dropping to 0) and dim the ordinary overlay material while
    // leaving the pinned material crisp.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = viewport_protocol::QualityPolicy::Adaptive;
    app.update();

    let adaptive_stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(!adaptive_stats.grouped_outline_fallback);
    assert_eq!(adaptive_stats.total_segments, 3);
    let visible_count = usize::from(is_edge_visible(app.world(), first))
        + usize::from(is_edge_visible(app.world(), second));
    assert_eq!(visible_count, 1);
    let adaptive_alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&edge_mats.ordinary)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!(adaptive_alpha < 0.9 - 1e-3);
    let pinned_alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&edge_mats.pinned)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!((pinned_alpha - 0.9).abs() < 1e-3);
}

#[test]
fn feature_edges_react_dynamically_to_hover_and_selection_without_mesh_changes() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // 3 triangles = 9 segments > 6-segment cap: progressive admission fits 2
        // ordinary triangles; hovering or selecting promotes pinned targets first.
        .insert_resource(edge_cache_with_budget(6))
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<HoveredTarget>()
        .add_systems(Update, sync_edge_overlays);

    let edge_mats = insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let mut entries = [
        (
            app.world_mut()
                .spawn((UsdPrimRef::new("/A"), Mesh3d(tri_handle.clone())))
                .id(),
            "/A",
        ),
        (
            app.world_mut()
                .spawn((UsdPrimRef::new("/B"), Mesh3d(tri_handle.clone())))
                .id(),
            "/B",
        ),
        (
            app.world_mut()
                .spawn((UsdPrimRef::new("/C"), Mesh3d(tri_handle)))
                .id(),
            "/C",
        ),
    ];
    entries.sort_by_key(|(entity, _)| entity.to_bits());
    let [(first, _), (second, _), (third, third_path)] = entries;

    // Frame 1: unpinned under cap=6 progressively admits the top 2 ordinary triangles (first, second).
    app.update();
    let frame1 = *app.world().resource::<EdgeOverlayStats>();
    assert!(!frame1.grouped_outline_fallback);
    assert_eq!(frame1.total_segments, 6);
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));

    // Frame 2: hover `third` without touching Mesh3d -> `third` promoted ahead of `second`.
    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(viewport_protocol::SceneAnchor::active_session(third_path));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert!(is_edge_visible(app.world(), third));
    assert!(is_edge_visible(app.world(), first));
    assert!(!is_edge_visible(app.world(), second));

    // Frame 3: keep HoveredTarget unchanged and select `second` -> promoted solely via added_selection.
    app.world_mut()
        .entity_mut(second)
        .insert(SelectionBaseMaterial(edge_mats.ordinary.clone()));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert!(is_edge_visible(app.world(), second));
    assert!(is_edge_visible(app.world(), third));
    assert!(!is_edge_visible(app.world(), first));

    // Frame 4: clear hover and select `first` so both `first` and `second` are selected.
    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    app.world_mut()
        .entity_mut(first)
        .insert(SelectionBaseMaterial(edge_mats.ordinary));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));

    // Frame 5: batch-deselect both `first` and `second` in the same frame -> demoted via removed_selection,
    // returning their overlays to the ordinary material under progressive admission.
    app.world_mut()
        .entity_mut(first)
        .remove::<SelectionBaseMaterial>();
    app.world_mut()
        .entity_mut(second)
        .remove::<SelectionBaseMaterial>();
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    let first_child = edge_child(app.world(), first).expect("first overlay");
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(first_child)
            .unwrap()
            .0,
        app.world().resource::<EdgeOverlayMaterial>().ordinary
    );

    // Frame 6: sentinel check proving RemovedComponents drained every deselection
    // event in Frame 5 instead of leaving the second removal unread for Frame 6.
    app.world_mut()
        .resource_mut::<EdgeOverlayStats>()
        .total_segments = 999;
    app.update();
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        999
    );
}

#[test]
fn feature_edges_react_to_governor_budget_scale_without_mesh_changes() {
    use std::time::{Duration, Instant};

    use crate::viewport::rendering::governor::{
        FrameSampleCondition, GovernorFrameSample, ViewQualityGovernor,
    };

    let mut governor = ViewQualityGovernor::default();
    governor.sync_configuration(
        viewport_protocol::QualityPolicy::Adaptive,
        viewport_protocol::QualityFloor::Low,
    );

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                quality_policy: viewport_protocol::QualityPolicy::Adaptive,
                quality_floor: viewport_protocol::QualityFloor::Low,
                ..Default::default()
            },
            ..Default::default()
        })
        // Cap = 6 admits both 3-segment triangles at scale 1.0, but drops to
        // round(6 * 0.85) = 5 < 6 once the governor steps down to High.
        .insert_resource(edge_cache_with_budget(6))
        .insert_resource(governor)
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);

    let edge_mats = insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let first = app
        .world_mut()
        .spawn((UsdPrimRef::new("/A"), Mesh3d(tri_handle.clone())))
        .id();
    let second = app
        .world_mut()
        .spawn((UsdPrimRef::new("/B"), Mesh3d(tri_handle)))
        .id();

    // Frame 1: scale 1.0 admits both triangles (6 segments).
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert!(
        !app.world()
            .resource::<EdgeOverlayStats>()
            .grouped_outline_fallback
    );
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));

    // Drive sustained slow samples to step the governor down without touching Mesh3d.
    let start = Instant::now();
    {
        let mut gov = app.world_mut().resource_mut::<ViewQualityGovernor>();
        for step in 0..6u64 {
            let _ = gov.observe(
                GovernorFrameSample {
                    epoch: 0,
                    target_frame_ms: 16.666,
                    cpu_duration_ms: 35.0,
                    gpu_duration_ms: None,
                    gpu_timing_available: false,
                    upload_duration_ms: None,
                    submitted_draw_batches: Some(200),
                    submitted_triangles: Some(100_000),
                    draw_counters_complete: true,
                    includes_gpu_indirect_culling: false,
                    condition: FrameSampleCondition::SteadyState,
                },
                start + Duration::from_millis(step * 20),
            );
        }
        assert!(gov.directives().edge_budget_scale < 1.0);
    }

    // Frame 2: budget_scale_changed shrinks admitted overlays progressively to 1 triangle (3 <= 5).
    app.update();
    let degraded = *app.world().resource::<EdgeOverlayStats>();
    assert!(!degraded.grouped_outline_fallback);
    assert_eq!(degraded.total_segments, 3);
    let visible_count = usize::from(is_edge_visible(app.world(), first))
        + usize::from(is_edge_visible(app.world(), second));
    assert_eq!(visible_count, 1);
    let alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&edge_mats.ordinary)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!(alpha < 0.9 - 1e-3);
}

#[test]
fn budget_tie_breaking_is_deterministic_across_selection_archetype_changes() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // 4 triangles (12 segments) under a 6-segment cap: only 2 pinned entities fit.
        .insert_resource(edge_cache_with_budget(6))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);

    let edge_mats = insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let mut entities: Vec<Entity> = ["/A", "/B", "/C", "/D"]
        .into_iter()
        .map(|path| {
            app.world_mut()
                .spawn((UsdPrimRef::new(path), Mesh3d(tri_handle.clone())))
                .id()
        })
        .collect();
    entities.sort_by_key(|entity| entity.to_bits());
    let [first, second, third, _fourth] = [entities[0], entities[1], entities[2], entities[3]];

    // Select first three entities; lowest two entity bits must be admitted.
    for entity in [first, second, third] {
        app.world_mut()
            .entity_mut(entity)
            .insert(SelectionBaseMaterial(edge_mats.ordinary.clone()));
    }
    app.update();
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));

    // Move `first` out of and back into the selected archetype, changing table iteration order.
    app.world_mut()
        .entity_mut(first)
        .remove::<SelectionBaseMaterial>();
    app.update();
    app.world_mut()
        .entity_mut(first)
        .insert(SelectionBaseMaterial(edge_mats.ordinary));
    app.update();

    // Stable entity-bit tie-breaking must admit the exact same pair [first, second].
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));
}

#[test]
fn camera_frustum_and_visibility_filters_skip_offscreen_and_hidden_meshes_without_extracting() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .insert_resource(edge_cache_with_budget(100))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let camera_tf = Transform::from_xyz(0.0, 0.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y);
    let mut visible_entities = VisibleEntities::default();
    let visible_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let offscreen_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let hidden_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let frame0_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let culled_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let no_cull_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());

    let visible_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Visible"),
            Mesh3d(visible_mesh),
            Transform::from_xyz(0.0, 0.0, 0.0),
            GlobalTransform::from_xyz(0.0, 0.0, 0.0),
            Visibility::Inherited,
            InheritedVisibility::VISIBLE,
            ViewVisibility::HIDDEN,
        ))
        .id();
    let offscreen_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/BehindCamera"),
            Mesh3d(offscreen_mesh),
            Transform::from_xyz(0.0, 0.0, 50.0),
            GlobalTransform::from_xyz(0.0, 0.0, 50.0),
        ))
        .id();
    let hidden_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Hidden"),
            Mesh3d(hidden_mesh),
            Transform::from_xyz(0.0, 0.0, 0.0),
            GlobalTransform::from_xyz(0.0, 0.0, 0.0),
            Visibility::Hidden,
        ))
        .id();
    // Newly spawned entity with default Visibility::Inherited (auto-required
    // InheritedVisibility::HIDDEN while Added) must NOT be dropped on frame 0.
    let frame0_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/FrameZero"),
            Mesh3d(frame0_mesh),
            Transform::from_xyz(0.5, 0.0, 0.0),
            GlobalTransform::from_xyz(0.5, 0.0, 0.0),
            Visibility::Inherited,
        ))
        .id();

    app.world_mut().spawn((
        Camera3d::default(),
        Camera::default(),
        camera_tf,
        GlobalTransform::from(camera_tf),
        Projection::Perspective(PerspectiveProjection::default()),
        visible_entities.clone(),
    ));

    // Frame 1: only visible_entity and frame0_entity are extracted; off-screen and
    // explicitly Visibility::Hidden meshes are skipped without extraction.
    app.update();
    assert!(is_edge_visible(app.world(), visible_entity));
    assert!(is_edge_visible(app.world(), frame0_entity));
    assert!(!is_edge_visible(app.world(), offscreen_entity));
    assert!(!is_edge_visible(app.world(), hidden_entity));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 2);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);

    // Populate VisibleEntities and spawn a ViewVisibility::HIDDEN entity vs one with NoCpuCulling.
    visible_entities.push(visible_entity, std::any::TypeId::of::<Mesh3d>());
    let culled_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/ViewCulled"),
            Mesh3d(culled_mesh),
            Transform::from_xyz(0.0, 0.0, 0.0),
            GlobalTransform::from_xyz(0.0, 0.0, 0.0),
            Visibility::Inherited,
            InheritedVisibility::VISIBLE,
            ViewVisibility::HIDDEN,
        ))
        .id();
    let no_cull_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/NoCpuCull"),
            Mesh3d(no_cull_mesh),
            Transform::from_xyz(0.0, 0.0, 0.0),
            GlobalTransform::from_xyz(0.0, 0.0, 0.0),
            Visibility::Inherited,
            InheritedVisibility::VISIBLE,
            ViewVisibility::HIDDEN,
            NoCpuCulling,
        ))
        .id();
    // Mark `visible_entity` ViewVisibility visible and publish VisibleEntities on the camera.
    app.world_mut()
        .entity_mut(visible_entity)
        .insert(ViewVisibility::VISIBLE);
    let cam_entity = app
        .world_mut()
        .query_filtered::<Entity, With<Camera3d>>()
        .single(app.world())
        .unwrap();
    app.world_mut()
        .entity_mut(cam_entity)
        .insert(visible_entities);

    // Frame 2: entities just spawned / camera signature updated (`has_visible_entities` transitioned).
    app.update();
    // Frame 3: steady frame after ViewVisibility is authoritative; trigger pass via minor visibility touch on culled_entity.
    app.world_mut()
        .entity_mut(culled_entity)
        .insert(ViewVisibility::HIDDEN);
    app.update();

    assert!(is_edge_visible(app.world(), visible_entity));
    assert!(is_edge_visible(app.world(), no_cull_entity));
    assert!(!is_edge_visible(app.world(), culled_entity));
}

#[test]
fn camera_projected_size_and_distance_rank_ordinary_edges_and_ignore_micro_jitter() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // Budget fits only ONE cube (12 creases).
        .insert_resource(edge_cache_with_budget(12))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let small_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let large_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(4.0));

    // Spawn two entities, sort by Entity::to_bits(), and assign `small_far` the
    // LOWER bit key so `large_near` can win ONLY via projected screen-space size.
    let mut pair = [
        app.world_mut().spawn_empty().id(),
        app.world_mut().spawn_empty().id(),
    ];
    pair.sort_by_key(|entity| entity.to_bits());
    let [small_far, large_near] = pair;
    app.world_mut().entity_mut(small_far).insert((
        UsdPrimRef::new("/SmallFar"),
        Mesh3d(small_mesh),
        Transform::from_xyz(0.0, 0.0, -20.0),
        GlobalTransform::from_xyz(0.0, 0.0, -20.0),
    ));
    app.world_mut().entity_mut(large_near).insert((
        UsdPrimRef::new("/LargeNear"),
        Mesh3d(large_mesh),
        Transform::from_xyz(0.0, 0.0, -5.0),
        GlobalTransform::from_xyz(0.0, 0.0, -5.0),
    ));
    assert!(small_far.to_bits() < large_near.to_bits());

    let camera_tf =
        Transform::from_xyz(0.0, 0.0, 5.0).looking_at(Vec3::new(0.0, 0.0, -10.0), Vec3::Y);
    let camera = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            Camera::default(),
            camera_tf,
            GlobalTransform::from(camera_tf),
            Projection::Perspective(PerspectiveProjection::default()),
        ))
        .id();

    // Frame 1: larger nearby cube must beat smaller distant cube despite higher entity bits.
    app.update();
    assert!(is_edge_visible(app.world(), large_near));
    assert!(!is_edge_visible(app.world(), small_far));
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        12
    );

    // Frame 2: micro-jitter camera by 1e-4 (inside quantization bucket) -> zero re-rank work!
    let jitter_tf =
        Transform::from_xyz(0.0001, 0.0, 5.0001).looking_at(Vec3::new(0.0, 0.0, -10.0), Vec3::Y);
    app.world_mut()
        .entity_mut(camera)
        .insert((jitter_tf, GlobalTransform::from(jitter_tf)));
    app.world_mut()
        .resource_mut::<EdgeOverlayStats>()
        .total_segments = 777;
    app.update();
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        777,
        "micro-jitter must not trigger budget re-ranking"
    );

    // Frame 3: move camera directly next to `small_far` facing -Z so `large_near` is now behind camera.
    let moved_tf =
        Transform::from_xyz(0.0, 0.0, -15.0).looking_at(Vec3::new(0.0, 0.0, -25.0), Vec3::Y);
    app.world_mut()
        .entity_mut(camera)
        .insert((moved_tf, GlobalTransform::from(moved_tf)));
    app.update();
    assert!(is_edge_visible(app.world(), small_far));
    assert!(!is_edge_visible(app.world(), large_near));
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        12
    );
}

#[test]
fn selected_projection_pins_edges_without_color_override_and_keeps_pinned_material_crisp() {
    use crate::viewport::navigation::selection::{
        SelectedTargets, sync_selected_renderable_projection,
    };
    use crate::viewport::presentation::ViewerSettingsState;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // 3 triangles = 9 segments under cap = 6; ordinary demand overflows, dimming ordinary material.
        .insert_resource(edge_cache_with_budget(6))
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<SelectedTargets>()
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<ViewerSettingsState>()
        .add_systems(
            Update,
            (sync_selected_renderable_projection, sync_edge_overlays).chain(),
        );
    let edge_mats = insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let mut triple = [
        app.world_mut().spawn_empty().id(),
        app.world_mut().spawn_empty().id(),
        app.world_mut().spawn_empty().id(),
    ];
    triple.sort_by_key(|entity| entity.to_bits());
    let [ordinary_a, ordinary_b, selected_c] = triple;
    app.world_mut()
        .entity_mut(ordinary_a)
        .insert((UsdPrimRef::new("/OrdA"), Mesh3d(tri_handle.clone())));
    app.world_mut()
        .entity_mut(ordinary_b)
        .insert((UsdPrimRef::new("/OrdB"), Mesh3d(tri_handle.clone())));
    app.world_mut()
        .entity_mut(selected_c)
        .insert((UsdPrimRef::new("/SelC"), Mesh3d(tri_handle)));
    assert!(ordinary_a.to_bits() < selected_c.to_bits());
    assert!(ordinary_b.to_bits() < selected_c.to_bits());

    // Register /SelC in SceneAnchorIndex and select it WITHOUT inserting SelectionBaseMaterial.
    let anchor = viewport_protocol::SceneAnchor::active_session("/SelC");
    app.insert_resource(SceneAnchorIndex::from_test_entity(
        anchor.clone(),
        selected_c,
    ));
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .add(anchor, true)
        .expect("selection target added");

    app.update();

    assert!(is_edge_visible(app.world(), selected_c));
    let selected_child = edge_child(app.world(), selected_c).expect("selected overlay spawned");
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(selected_child)
            .unwrap()
            .0,
        edge_mats.pinned
    );
    let ordinary_child = edge_child(app.world(), ordinary_a).expect("top ordinary overlay spawned");
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(ordinary_child)
            .unwrap()
            .0,
        edge_mats.ordinary
    );
    assert!(!is_edge_visible(app.world(), ordinary_b));

    let ordinary_alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&edge_mats.ordinary)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    let pinned_alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&edge_mats.pinned)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!(ordinary_alpha < 0.9 - 1e-3);
    assert!((pinned_alpha - 0.9).abs() < 1e-3);
}

#[test]
fn pinned_overflow_renders_single_grouped_outline_line_list_and_hides_when_cleared() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // Cap = 39: 1 hovered triangle (3 segs) + 3 selected cubes (36 segs) = 39 + 12 (4th cube) = 51 > 39.
        // 3 distinct overflowing/pinned groups -> reserve up to 36 -> fits hovered (3) + grouped AABB outlines!
        .insert_resource(edge_cache_with_budget(39))
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<HoveredTarget>()
        .add_systems(Update, sync_edge_overlays);
    let edge_mats = insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let cube_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(2.0));

    let hovered = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Hovered"),
            Mesh3d(tri_handle),
            Aabb::from_min_max(Vec3::ZERO, Vec3::ONE),
        ))
        .id();
    let sel_a = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/GroupA"),
            Mesh3d(cube_handle.clone()),
            Transform::from_xyz(10.0, 0.0, 0.0),
            GlobalTransform::from_xyz(10.0, 0.0, 0.0),
            SelectionBaseMaterial(edge_mats.ordinary.clone()),
        ))
        .id();
    let sel_b = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/GroupB"),
            Mesh3d(cube_handle.clone()),
            Transform::from_xyz(20.0, 0.0, 0.0),
            GlobalTransform::from_xyz(20.0, 0.0, 0.0),
            SelectionBaseMaterial(edge_mats.ordinary.clone()),
        ))
        .id();
    let sel_c = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/GroupB"),
            Mesh3d(cube_handle.clone()),
            Transform::from_xyz(24.0, 0.0, 0.0),
            GlobalTransform::from_xyz(24.0, 0.0, 0.0),
            SelectionBaseMaterial(edge_mats.ordinary.clone()),
        ))
        .id();
    let sel_d = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/GroupA"),
            Mesh3d(cube_handle),
            Transform::from_xyz(14.0, 0.0, 0.0),
            GlobalTransform::from_xyz(14.0, 0.0, 0.0),
            SelectionBaseMaterial(edge_mats.ordinary.clone()),
        ))
        .id();

    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(viewport_protocol::SceneAnchor::active_session("/Hovered"));

    app.update();

    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.grouped_outline_fallback);
    assert!(stats.total_segments <= 39);
    assert!(is_edge_visible(app.world(), hovered));

    let grouped_entities: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<GroupedEdgeOutline>>()
        .iter(app.world())
        .collect();
    assert_eq!(
        grouped_entities.len(),
        1,
        "grouped outline fallback must render in a single managed draw call"
    );
    let grouped_entity = grouped_entities[0];
    assert!(app.world().get::<EdgeOverlay>(grouped_entity).is_some());
    assert!(
        app.world()
            .get::<bevy::pbr::wireframe::NoWireframe>(grouped_entity)
            .is_some()
    );
    assert_eq!(
        app.world().get::<Visibility>(grouped_entity),
        Some(&Visibility::Inherited)
    );
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(grouped_entity)
            .unwrap()
            .0,
        edge_mats.pinned
    );
    let grouped_mesh_id = app.world().get::<Mesh3d>(grouped_entity).unwrap().0.id();
    let grouped_mesh = app
        .world()
        .resource::<Assets<Mesh>>()
        .get(grouped_mesh_id)
        .expect("grouped outline mesh exists");
    assert_eq!(
        grouped_mesh.primitive_topology(),
        PrimitiveTopology::LineList
    );
    let grouped_segments = grouped_mesh.indices().unwrap().len() / 2;
    // 2 overflowing logical groups (/GroupA and /GroupB) -> 2 * 12 = 24 segments.
    assert_eq!(grouped_segments, 24);
    assert_eq!(stats.total_segments, 3 + 24);

    // Clear selection: pinned demand drops below exit threshold -> grouped outline hides cleanly.
    for entity in [sel_a, sel_b, sel_c, sel_d] {
        app.world_mut()
            .entity_mut(entity)
            .remove::<SelectionBaseMaterial>();
    }
    app.update();

    let recovered = *app.world().resource::<EdgeOverlayStats>();
    assert!(!recovered.grouped_outline_fallback);
    assert_eq!(
        app.world().get::<Visibility>(grouped_entity),
        Some(&Visibility::Hidden)
    );
}

#[test]
fn over_cap_admitted_mesh_shrink_re_admits_hidden_sibling_and_reports_exact_segments() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // Cap = 7: two quads (4 + 4 = 8 > 7) admit only `first`, hiding `second`.
        .insert_resource(edge_cache_with_budget(7))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let quad_a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let quad_b = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let tri_small = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());

    let mut pair = [
        app.world_mut().spawn_empty().id(),
        app.world_mut().spawn_empty().id(),
    ];
    pair.sort_by_key(|entity| entity.to_bits());
    let [first, second] = pair;
    app.world_mut()
        .entity_mut(first)
        .insert((UsdPrimRef::new("/First"), Mesh3d(quad_a)));
    app.world_mut()
        .entity_mut(second)
        .insert((UsdPrimRef::new("/Second"), Mesh3d(quad_b)));

    // Frame 1: over cap (8 > 7) -> `first` admitted (4 segs), `second` hidden.
    app.update();
    assert!(is_edge_visible(app.world(), first));
    assert!(!is_edge_visible(app.world(), second));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 4);

    // Frame 2: steady frame drains deferred AssetEvent::Added.
    app.update();

    // Frame 3: shrink admitted `first` from quad (4) to triangle (3) so total drops to 3 + 4 = 7 <= 7.
    // Reallocation must fire and re-admit previously hidden `second` with exact total_segments = 7.
    app.world_mut().entity_mut(first).insert(Mesh3d(tri_small));
    app.update();
    assert!(is_edge_visible(app.world(), first));
    assert!(
        is_edge_visible(app.world(), second),
        "shrinking an admitted mesh below cap must re-admit previously hidden ordinary siblings"
    );
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 7);
}

#[test]
fn over_cap_hidden_mesh_shrink_re_admits_without_segment_underflow() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // Cap = 7: `first` quad (4) + `second` cube (12) = 16 > 7 -> `first` admitted (4), `second` hidden.
        .insert_resource(edge_cache_with_budget(7))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let quad_a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let cube_b = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let tri_small = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());

    let mut pair = [
        app.world_mut().spawn_empty().id(),
        app.world_mut().spawn_empty().id(),
    ];
    pair.sort_by_key(|entity| entity.to_bits());
    let [first, second] = pair;
    app.world_mut()
        .entity_mut(first)
        .insert((UsdPrimRef::new("/Admitted"), Mesh3d(quad_a)));
    app.world_mut()
        .entity_mut(second)
        .insert((UsdPrimRef::new("/HiddenLarge"), Mesh3d(cube_b)));

    app.update();
    assert!(is_edge_visible(app.world(), first));
    assert!(!is_edge_visible(app.world(), second));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 4);

    // Frame 2: steady frame drains deferred AssetEvent::Added.
    app.update();

    // Frame 3: shrink hidden `second` from 12 segments down to 3 segments so total drops 16 -> 7 <= 7.
    // Must reallocate cleanly without subtracting hidden `second`'s 12 segments from `stats.total_segments` (4).
    app.world_mut().entity_mut(second).insert(Mesh3d(tri_small));
    app.update();
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 7);
}

#[test]
fn under_cap_incremental_edit_keeps_fast_path_without_marking_sibling_changed() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .insert_resource(edge_cache_with_budget(100))
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<ChangedOverlayMeshes>()
        .add_systems(
            Update,
            (sync_edge_overlays, record_changed_overlay_meshes).chain(),
        );
    insert_edge_overlay_materials(&mut app);

    let tri_a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let tri_b = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let quad_a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());

    let source_a = app
        .world_mut()
        .spawn((UsdPrimRef::new("/FastA"), Mesh3d(tri_a)))
        .id();
    let source_b = app
        .world_mut()
        .spawn((UsdPrimRef::new("/FastB"), Mesh3d(tri_b)))
        .id();

    app.update();
    let overlay_a = edge_child(app.world(), source_a).expect("overlay A spawned");
    let overlay_b = edge_child(app.world(), source_b).expect("overlay B spawned");
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);

    app.update();
    assert!(app.world().resource::<ChangedOverlayMeshes>().0.is_empty());

    // Steady under-cap incremental edit updates only overlay A and leaves sibling B untouched.
    app.world_mut().entity_mut(source_a).insert(Mesh3d(quad_a));
    app.update();
    let changed = &app.world().resource::<ChangedOverlayMeshes>().0;
    assert_eq!(changed, &vec![overlay_a]);
    assert!(!changed.contains(&overlay_b));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 7);
}

#[test]
fn over_cap_deferred_asset_added_event_does_not_trigger_spurious_full_pass() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        // Cap = 7: two quads (4 + 4 = 8 > 7) keep cache over cap after Frame 1.
        .insert_resource(edge_cache_with_budget(7))
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let quad_a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let quad_b = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());

    app.world_mut()
        .spawn((UsdPrimRef::new("/OverA"), Mesh3d(quad_a)));
    app.world_mut()
        .spawn((UsdPrimRef::new("/OverB"), Mesh3d(quad_b)));

    // Frame 1: builds and binds both meshes while over cap; PostUpdate queues AssetEvent::Added.
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 4);
    assert_eq!(
        app.world()
            .resource::<EdgeOverlayCache>()
            .last_total_requested_segments,
        8
    );

    // Frame 2: deferred AssetEvent::Added triggers AssetChanged<Mesh3d> while `was_over_cap == true`,
    // but `incremental` is empty so `full_pass` must NOT run (sentinel 777 stays untouched).
    app.world_mut()
        .resource_mut::<EdgeOverlayStats>()
        .total_segments = 777;
    app.update();
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        777,
        "deferred AssetEvent::Added while over cap must not trigger a spurious full pass"
    );
}

#[test]
fn feature_edges_suppress_under_wireframe_mode_and_restore_on_shaded_and_uniform_color() {
    use viewport_protocol::RenderMode;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                render_mode: RenderMode::Shaded,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let quad_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Panel"), Mesh3d(quad_handle)))
        .id();

    // Frame 1: Shaded + feature_edges ON -> feature overlay active.
    app.update();
    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(stats.feature_edges_active);
    assert_eq!(stats.total_segments, 4);
    assert!(is_edge_visible(app.world(), source));

    // Frame 2: Wireframe suppresses Feature edges without mutating feature_edges toggle.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Wireframe;
    app.update();
    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(
        !stats.enabled,
        "Wireframe mode must suppress Feature edge overlays when edges == false"
    );
    assert!(!stats.feature_edges_active);
    assert_eq!(stats.total_segments, 0);
    assert!(!is_edge_visible(app.world(), source));
    assert!(
        app.world()
            .resource::<DisplayToggles>()
            .renderer
            .feature_edges,
        "suppressing Feature edges under Wireframe must not mutate toggles.renderer.feature_edges"
    );

    // Frame 3: UniformColor restores Feature edges automatically.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();
    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(stats.feature_edges_active);
    assert_eq!(stats.total_segments, 4);
    assert!(is_edge_visible(app.world(), source));

    // Frame 4 -> 5: Wireframe -> Shaded suppresses and restores cleanly.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Wireframe;
    app.update();
    assert!(!app.world().resource::<EdgeOverlayStats>().enabled);
    assert!(!is_edge_visible(app.world(), source));

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();
    assert!(app.world().resource::<EdgeOverlayStats>().enabled);
    assert!(
        app.world()
            .resource::<EdgeOverlayStats>()
            .feature_edges_active
    );
    assert!(is_edge_visible(app.world(), source));

    // Frame 6: Explicit wireframe `edges: true` remains independent in Wireframe render mode.
    app.world_mut().resource_mut::<DisplayToggles>().renderer = RendererConfiguration {
        edges: true,
        feature_edges: true,
        render_mode: RenderMode::Wireframe,
        ..Default::default()
    };
    app.update();
    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(!stats.feature_edges_active);
    assert!(is_edge_visible(app.world(), source));
}

#[test]
fn dynamically_deformed_direct_and_subset_meshes_skip_static_feature_edges_while_static_sibling_renders()
 {
    use std::sync::Arc;

    use bevy::mesh::morph::MeshMorphWeights;
    use bevy::mesh::skinning::SkinnedMesh;
    use usd_bevy::ExtendedSkinMesh;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let static_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let static_subset_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let skinned_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let extended_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let morph_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let subset_skinned_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let replacement_quad = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());

    let static_direct = app
        .world_mut()
        .spawn((UsdPrimRef::new("/StaticDirect"), Mesh3d(static_quad)))
        .id();
    let static_subset = app
        .world_mut()
        .spawn((
            UsdMeshSubsetPart {
                mesh_path: Arc::from("/StaticSplit"),
                subset_path: Some(Arc::from("/StaticSplit/MatA")),
                face_indices: Arc::from([0, 1]),
            },
            Mesh3d(static_subset_quad),
        ))
        .id();
    let skinned_direct = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/SkinnedWing"),
            Mesh3d(skinned_quad),
            SkinnedMesh::default(),
        ))
        .id();
    let extended_direct = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/ExtendedWing"),
            Mesh3d(extended_quad),
            ExtendedSkinMesh,
        ))
        .id();
    let morph_direct = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/MorphWing"),
            Mesh3d(morph_quad),
            MeshMorphWeights::Value { weights: vec![0.5] },
        ))
        .id();
    let skinned_subset = app
        .world_mut()
        .spawn((
            UsdMeshSubsetPart {
                mesh_path: Arc::from("/AnimatedBird"),
                subset_path: Some(Arc::from("/AnimatedBird/WingSubset")),
                face_indices: Arc::from([0, 1]),
            },
            Mesh3d(subset_skinned_quad),
            SkinnedMesh::default(),
        ))
        .id();

    // Frame 1: only the 2 static entities receive feature edges; all 4 deformed entities are skipped.
    app.update();
    assert!(is_edge_visible(app.world(), static_direct));
    assert!(is_edge_visible(app.world(), static_subset));
    for deformed in [
        skinned_direct,
        extended_direct,
        morph_direct,
        skinned_subset,
    ] {
        assert_eq!(
            edge_child(app.world(), deformed),
            None,
            "dynamically deformed entity must not receive a static bind-pose feature edge child"
        );
        assert!(
            !app.world()
                .resource::<EdgeOverlayCache>()
                .entity_meshes
                .contains_key(&deformed)
        );
    }
    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert_eq!(stats.total_segments, 8);
    assert_eq!(stats.cached_meshes, 2);

    // Frame 2 (steady-state incremental path): replacing Mesh3d on an already-deformed entity
    // and spawning a new skinned entity must still produce zero static feature edges for them.
    app.world_mut()
        .entity_mut(skinned_direct)
        .insert(Mesh3d(replacement_quad.clone()));
    let late_skinned = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/LateSkinned"),
            Mesh3d(replacement_quad),
            SkinnedMesh::default(),
        ))
        .id();
    app.update();

    assert_eq!(edge_child(app.world(), skinned_direct), None);
    assert_eq!(edge_child(app.world(), late_skinned), None);
    assert!(is_edge_visible(app.world(), static_direct));
    assert!(is_edge_visible(app.world(), static_subset));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 8);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 2);
}

#[test]
fn dynamic_deformation_attach_clears_existing_feature_edge_overlay_and_detach_readmits() {
    use std::sync::Arc;

    use bevy::mesh::morph::MeshMorphWeights;
    use bevy::mesh::skinning::SkinnedMesh;
    use usd_bevy::ExtendedSkinMesh;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays);
    insert_edge_overlay_materials(&mut app);

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let quad_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let subset_tri = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());

    let subject = app
        .world_mut()
        .spawn((UsdPrimRef::new("/DynamicSubject"), Mesh3d(tri_handle)))
        .id();
    let static_sibling = app
        .world_mut()
        .spawn((UsdPrimRef::new("/StaticSibling"), Mesh3d(quad_handle)))
        .id();
    let subset_subject = app
        .world_mut()
        .spawn((
            UsdMeshSubsetPart {
                mesh_path: Arc::from("/DynamicSplit"),
                subset_path: Some(Arc::from("/DynamicSplit/Part")),
                face_indices: Arc::from([0]),
            },
            Mesh3d(subset_tri),
        ))
        .id();

    // Frame 1: all three start static -> 3 + 4 + 3 = 10 segments, 3 cached meshes.
    app.update();
    assert!(is_edge_visible(app.world(), subject));
    assert!(is_edge_visible(app.world(), static_sibling));
    assert!(is_edge_visible(app.world(), subset_subject));
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        10
    );
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 3);

    // Frame 2: SkinnedMesh attaches dynamically to subject, ExtendedSkinMesh to subset_subject.
    app.world_mut().entity_mut(subject).insert((
        SkinnedMesh::default(),
        MeshMorphWeights::Value {
            weights: vec![0.25],
        },
    ));
    app.world_mut()
        .entity_mut(subset_subject)
        .insert(ExtendedSkinMesh);
    app.update();

    assert_eq!(
        edge_child(app.world(), subject),
        None,
        "attaching SkinnedMesh must immediately clear pre-existing EdgeOverlay child"
    );
    assert_eq!(
        edge_child(app.world(), subset_subject),
        None,
        "attaching ExtendedSkinMesh to UsdMeshSubsetPart must clear its EdgeOverlay child"
    );
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .contains_key(&subject)
    );
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .entity_segments
            .contains_key(&subject)
    );
    assert!(is_edge_visible(app.world(), static_sibling));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 4);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);

    // Frame 3: removing only SkinnedMesh while MeshMorphWeights remains keeps subject excluded.
    app.world_mut().entity_mut(subject).remove::<SkinnedMesh>();
    app.update();
    assert_eq!(edge_child(app.world(), subject), None);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 4);

    // Frame 4: removing MeshMorphWeights alone re-admits subject while subset_subject stays excluded.
    app.world_mut()
        .entity_mut(subject)
        .remove::<MeshMorphWeights>();
    app.update();

    assert!(is_edge_visible(app.world(), subject));
    assert_eq!(edge_child(app.world(), subset_subject), None);
    assert!(is_edge_visible(app.world(), static_sibling));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 7);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 2);

    // Frame 5: removing ExtendedSkinMesh alone re-admits subset_subject.
    app.world_mut()
        .entity_mut(subset_subject)
        .remove::<ExtendedSkinMesh>();
    app.update();

    assert!(is_edge_visible(app.world(), subject));
    assert!(is_edge_visible(app.world(), subset_subject));
    assert!(is_edge_visible(app.world(), static_sibling));
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        10
    );
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 3);

    // Frame 6: isolated SkinnedMesh attach clears static_sibling without affecting other entities.
    app.world_mut()
        .entity_mut(static_sibling)
        .insert(SkinnedMesh::default());
    app.update();

    assert_eq!(
        edge_child(app.world(), static_sibling),
        None,
        "attaching SkinnedMesh alone must clear pre-existing EdgeOverlay child"
    );
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .contains_key(&static_sibling)
    );
    assert!(
        !app.world()
            .resource::<EdgeOverlayCache>()
            .entity_segments
            .contains_key(&static_sibling)
    );
    assert!(is_edge_visible(app.world(), subject));
    assert!(is_edge_visible(app.world(), subset_subject));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 2);

    // Frame 7: isolated SkinnedMesh detach re-admits static_sibling cleanly.
    app.world_mut()
        .entity_mut(static_sibling)
        .remove::<SkinnedMesh>();
    app.update();

    assert!(is_edge_visible(app.world(), subject));
    assert!(is_edge_visible(app.world(), subset_subject));
    assert!(is_edge_visible(app.world(), static_sibling));
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().total_segments,
        10
    );
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 3);
}

const CPU_DEFORM_EDGE_TEST_USDA: &str = r#"#usda 1.0
def Material "MatA" {
    token outputs:surface.connect = </MatA/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.9, 0.2, 0.1)
        token outputs:surface
    }
}
def Material "MatB" {
    token outputs:surface.connect = </MatB/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.1, 0.3, 0.9)
        token outputs:surface
    }
}
def Mesh "StaticSibling" {
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
    point3f[] points = [(3, 0, 0), (4, 0, 0), (4, 1, 0), (3, 1, 0)]
}
def SkelRoot "RigRoot" {
    def Skeleton "Skel" {
        uniform token[] joints = ["Root", "Root/Tip"]
        uniform matrix4d[] bindTransforms = [
            ((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0,0,1)),
            ((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,1,0,1))
        ]
        uniform matrix4d[] restTransforms = [
            ((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0,0,1)),
            ((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,1,0,1))
        ]
        rel skel:animationSource = </RigRoot/Anim>
    }
    def SkelAnimation "Anim" {
        uniform token[] joints = ["Root", "Root/Tip"]
        float3[] translations.timeSamples = {
            0: [(0, 0, 0), (0, 1, 0)],
            10: [(0, 0, 0), (0, 2, 0)]
        }
        quatf[] rotations = [(1, 0, 0, 0), (1, 0, 0, 0)]
        half3[] scales = [(1, 1, 1), (1, 1, 1)]
    }
    def Mesh "DirectCpuSkin" (prepend apiSchemas = ["SkelBindingAPI"]) {
        rel skel:skeleton = </RigRoot/Skel>
        matrix4d primvars:skel:geomBindTransform = ((1,0,0,0), (0,1,0,0), (0,0,1,0), (0.5,0,0,1))
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        int[] primvars:skel:jointIndices = [0, 0, 1] (elementSize = 1, interpolation = "vertex")
        float[] primvars:skel:jointWeights = [1, 1, 1] (elementSize = 1, interpolation = "vertex")
    }
    def Mesh "SplitCpuSkin" (prepend apiSchemas = ["SkelBindingAPI"]) {
        rel skel:skeleton = </RigRoot/Skel>
        matrix4d primvars:skel:geomBindTransform = ((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0.5,0,1))
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(-2, 0, 0), (-1, 0, 0), (-1, 1, 0), (-2, 1, 0)]
        int[] primvars:skel:jointIndices = [0, 0, 1, 1] (elementSize = 1, interpolation = "vertex")
        float[] primvars:skel:jointWeights = [1, 1, 1, 1] (elementSize = 1, interpolation = "vertex")
        def GeomSubset "Lower" (prepend apiSchemas = ["MaterialBindingAPI"]) {
            uniform token elementType = "face"
            uniform token familyName = "materialBind"
            int[] indices = [0]
            rel material:binding = </MatA>
        }
        def GeomSubset "Upper" (prepend apiSchemas = ["MaterialBindingAPI"]) {
            uniform token elementType = "face"
            uniform token familyName = "materialBind"
            int[] indices = [1]
            rel material:binding = </MatB>
        }
    }
}
"#;

struct CpuDeformEdgeScene {
    app: App,
    static_sibling: Entity,
    direct_cpu_skin: Entity,
    split_cpu_skin_parent: Entity,
    split_subset_parts: Vec<Entity>,
}

fn build_cpu_deform_edge_scene() -> CpuDeformEdgeScene {
    use bevy::camera::visibility::VisibilityPlugin;
    use bevy::image::Image;
    use bevy::mesh::skinning::SkinnedMeshInverseBindposes;
    use bevy::transform::TransformPlugin;
    use usd_bevy::{
        CpuDeformBinding, ExtendedSkinMaterial, LiveStage, LiveStagePlugin, LiveStageSet,
        ProgressiveProjectionState, ProjectionReadiness, UsdPlugin, UsdSnippet,
    };

    let stage = UsdSnippet::new(CPU_DEFORM_EDGE_TEST_USDA)
        .open_stage()
        .expect("inline CPU-deform USDA stage must open");

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .add_plugins(TransformPlugin)
        .add_plugins(VisibilityPlugin)
        .add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_asset::<Mesh>()
        .init_asset::<Image>()
        .init_asset::<StandardMaterial>()
        .init_asset::<ExtendedSkinMaterial>()
        .init_asset::<SkinnedMeshInverseBindposes>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .add_systems(Update, sync_edge_overlays.after(LiveStageSet::Animation));
    insert_edge_overlay_materials(&mut app);

    app.world_mut().insert_non_send(LiveStage::new(stage));
    for _ in 0..64 {
        app.update();
        if app
            .world()
            .resource::<ProgressiveProjectionState>()
            .readiness()
            == ProjectionReadiness::Ready
        {
            break;
        }
    }
    assert_eq!(
        app.world()
            .resource::<ProgressiveProjectionState>()
            .readiness(),
        ProjectionReadiness::Ready,
        "inline stage must finish progressive projection"
    );

    let find_prim = |world: &mut World, path: &str| -> Entity {
        let mut query = world.query::<(Entity, &UsdPrimRef)>();
        query
            .iter(world)
            .find_map(|(entity, prim)| (prim.path == path).then_some(entity))
            .unwrap_or_else(|| panic!("expected projected entity for prim {path}"))
    };

    let static_sibling = find_prim(app.world_mut(), "/StaticSibling");
    let direct_cpu_skin = find_prim(app.world_mut(), "/RigRoot/DirectCpuSkin");
    let split_cpu_skin_parent = find_prim(app.world_mut(), "/RigRoot/SplitCpuSkin");
    let split_subset_parts: Vec<Entity> = app
        .world()
        .get::<Children>(split_cpu_skin_parent)
        .into_iter()
        .flat_map(|children| children.iter())
        .filter(|&child| app.world().get::<UsdMeshSubsetPart>(child).is_some())
        .collect();

    assert!(
        app.world()
            .get::<CpuDeformBinding>(static_sibling)
            .is_none(),
        "static sibling must not carry CpuDeformBinding"
    );
    assert!(
        app.world()
            .get::<CpuDeformBinding>(direct_cpu_skin)
            .is_some(),
        "non-identity geomBindTransform mesh must route to CpuDeformBinding via native_animation"
    );
    assert!(
        app.world().get::<Mesh3d>(direct_cpu_skin).is_some(),
        "direct CPU-deformed mesh must carry Mesh3d"
    );
    assert!(
        app.world()
            .get::<CpuDeformBinding>(split_cpu_skin_parent)
            .is_some(),
        "GeomSubset-split non-identity geomBindTransform parent must carry CpuDeformBinding"
    );
    assert!(
        app.world().get::<Mesh3d>(split_cpu_skin_parent).is_none(),
        "GeomSubset-split parent delegates Mesh3d to UsdMeshSubsetPart children"
    );
    assert_eq!(
        split_subset_parts.len(),
        2,
        "GeomSubset-split mesh must project two UsdMeshSubsetPart children"
    );
    for &part in &split_subset_parts {
        assert!(
            app.world().get::<Mesh3d>(part).is_some(),
            "each UsdMeshSubsetPart child must carry Mesh3d"
        );
        assert!(
            app.world().get::<CpuDeformBinding>(part).is_none(),
            "CpuDeformBinding lives on the split parent, not directly on UsdMeshSubsetPart children"
        );
    }

    CpuDeformEdgeScene {
        app,
        static_sibling,
        direct_cpu_skin,
        split_cpu_skin_parent,
        split_subset_parts,
    }
}

fn overlay_entity_count(world: &mut World) -> usize {
    world.query::<&EdgeOverlay>().iter(world).count()
}

#[test]
fn cpu_deform_binding_direct_and_subset_meshes_skip_feature_edges_while_static_sibling_and_wireframe_render()
 {
    use usd_bevy::StageTime;

    let mut scene = build_cpu_deform_edge_scene();

    // Under Feature mode, only the static sibling receives feature edges; both the
    // direct CpuDeformBinding mesh and the UsdMeshSubsetPart children under a
    // CpuDeformBinding parent emit zero overlays and zero segments.
    assert!(
        is_edge_visible(scene.app.world(), scene.static_sibling),
        "static sibling must keep feature edges"
    );
    assert_eq!(
        edge_child(scene.app.world(), scene.direct_cpu_skin),
        None,
        "direct CpuDeformBinding mesh must emit zero Feature EdgeOverlay children"
    );
    assert!(
        !scene
            .app
            .world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .contains_key(&scene.direct_cpu_skin)
    );
    for &part in &scene.split_subset_parts {
        assert_eq!(
            edge_child(scene.app.world(), part),
            None,
            "UsdMeshSubsetPart under CpuDeformBinding parent must emit zero Feature EdgeOverlay children"
        );
        assert!(
            !scene
                .app
                .world()
                .resource::<EdgeOverlayCache>()
                .entity_meshes
                .contains_key(&part)
        );
    }
    let stats = *scene.app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(stats.feature_edges_active);
    assert_eq!(stats.total_segments, 4);
    assert_eq!(stats.cached_meshes, 1);
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 1);

    // Stepping StageTime runs real CPU skinning via SkinRoute, replacing Mesh3d handles
    // on both direct and subset parts. The incremental sync path must continue excluding
    // them with zero additional edge mesh builds or overlays.
    let builds_before_play = stats.mesh_builds;
    let direct_mesh_before = scene
        .app
        .world()
        .get::<Mesh3d>(scene.direct_cpu_skin)
        .expect("direct mesh exists")
        .0
        .id();
    let part_meshes_before: Vec<_> = scene
        .split_subset_parts
        .iter()
        .map(|&part| {
            scene
                .app
                .world()
                .get::<Mesh3d>(part)
                .expect("subset mesh exists")
                .0
                .id()
        })
        .collect();

    scene.app.world_mut().resource_mut::<StageTime>().current = 10.0;
    scene.app.update();

    let direct_mesh_after = scene
        .app
        .world()
        .get::<Mesh3d>(scene.direct_cpu_skin)
        .expect("direct mesh updated")
        .0
        .id();
    assert_ne!(
        direct_mesh_after, direct_mesh_before,
        "animation tick must resample CPU-deformed direct mesh"
    );
    for (&part, before_id) in scene.split_subset_parts.iter().zip(part_meshes_before) {
        let after_id = scene
            .app
            .world()
            .get::<Mesh3d>(part)
            .expect("subset mesh updated")
            .0
            .id();
        assert_ne!(
            after_id, before_id,
            "animation tick must resample CPU-deformed UsdMeshSubsetPart mesh"
        );
        assert_eq!(edge_child(scene.app.world(), part), None);
    }
    assert_eq!(edge_child(scene.app.world(), scene.direct_cpu_skin), None);
    let stats_after_play = *scene.app.world().resource::<EdgeOverlayStats>();
    assert_eq!(stats_after_play.mesh_builds, builds_before_play);
    assert_eq!(stats_after_play.total_segments, 4);
    assert_eq!(stats_after_play.cached_meshes, 1);
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 1);

    // Updating bounds on excluded CPU-deformed entities (direct and subset parts)
    // must not trigger a spurious full pass on static siblings.
    scene.app.update();
    scene
        .app
        .world_mut()
        .entity_mut(scene.direct_cpu_skin)
        .insert(Aabb::from_min_max(Vec3::ZERO, Vec3::splat(2.0)));
    for &part in &scene.split_subset_parts {
        scene
            .app
            .world_mut()
            .entity_mut(part)
            .insert(Aabb::from_min_max(Vec3::ZERO, Vec3::splat(2.0)));
    }
    scene
        .app
        .world_mut()
        .resource_mut::<EdgeOverlayStats>()
        .total_segments = 777;
    scene.app.update();
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        777,
        "bounds updates on excluded CpuDeformBinding meshes must not trigger a spurious full pass"
    );

    // Explicit Wireframe overlay mode (`edges == true`) remains unaffected and renders
    // overlays for CPU-deformed meshes as well; returning to Feature mode clears them.
    scene
        .app
        .world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer = RendererConfiguration {
        edges: true,
        feature_edges: true,
        feature_edge_crease_angle_deg: 30,
        ..Default::default()
    };
    scene.app.update();

    assert!(is_edge_visible(scene.app.world(), scene.static_sibling));
    assert!(is_edge_visible(scene.app.world(), scene.direct_cpu_skin));
    for &part in &scene.split_subset_parts {
        assert!(is_edge_visible(scene.app.world(), part));
    }
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 4);

    scene
        .app
        .world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer = RendererConfiguration {
        edges: false,
        feature_edges: true,
        feature_edge_crease_angle_deg: 30,
        ..Default::default()
    };
    scene.app.update();

    assert!(is_edge_visible(scene.app.world(), scene.static_sibling));
    assert_eq!(edge_child(scene.app.world(), scene.direct_cpu_skin), None);
    for &part in &scene.split_subset_parts {
        assert_eq!(edge_child(scene.app.world(), part), None);
    }
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        4
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .cached_meshes,
        1
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 1);
}

#[test]
fn cpu_deform_binding_dynamic_detach_readmits_and_reattach_or_rebuild_clears_overlays() {
    use usd_bevy::{CpuDeformBinding, LiveStage};

    let mut scene = build_cpu_deform_edge_scene();
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        4
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 1);

    // 1. Removing CpuDeformBinding from the direct mesh re-admits its 3 feature edges
    //    on the next sync_edge_overlays tick while the split subset parts stay excluded.
    let direct_binding = scene
        .app
        .world_mut()
        .entity_mut(scene.direct_cpu_skin)
        .take::<CpuDeformBinding>()
        .expect("direct mesh initially has CpuDeformBinding");
    scene.app.update();

    assert!(is_edge_visible(scene.app.world(), scene.direct_cpu_skin));
    for &part in &scene.split_subset_parts {
        assert_eq!(edge_child(scene.app.world(), part), None);
    }
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        7
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .cached_meshes,
        2
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 2);

    // 2. Removing CpuDeformBinding from the split parent re-admits both UsdMeshSubsetPart
    //    children (3 segments each -> +6 = 13 total).
    let split_binding = scene
        .app
        .world_mut()
        .entity_mut(scene.split_cpu_skin_parent)
        .take::<CpuDeformBinding>()
        .expect("split parent initially has CpuDeformBinding");
    scene.app.update();

    for &part in &scene.split_subset_parts {
        assert!(is_edge_visible(scene.app.world(), part));
    }
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        13
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .cached_meshes,
        4
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 4);

    // 3. Re-attaching CpuDeformBinding to the direct mesh immediately clears and despawns
    //    its overlay and unbinds its cache consumer, leaving subset parts and static sibling.
    scene
        .app
        .world_mut()
        .entity_mut(scene.direct_cpu_skin)
        .insert(direct_binding);
    scene.app.update();

    assert_eq!(edge_child(scene.app.world(), scene.direct_cpu_skin), None);
    assert!(
        !scene
            .app
            .world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .contains_key(&scene.direct_cpu_skin)
    );
    assert!(
        !scene
            .app
            .world()
            .resource::<EdgeOverlayCache>()
            .entity_segments
            .contains_key(&scene.direct_cpu_skin)
    );
    for &part in &scene.split_subset_parts {
        assert!(is_edge_visible(scene.app.world(), part));
    }
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        10
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .cached_meshes,
        3
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 3);

    // 4. Re-attaching CpuDeformBinding to the split parent immediately clears and despawns
    //    both UsdMeshSubsetPart overlays and unbinds their cache consumers.
    scene
        .app
        .world_mut()
        .entity_mut(scene.split_cpu_skin_parent)
        .insert(split_binding);
    scene.app.update();

    for &part in &scene.split_subset_parts {
        assert_eq!(
            edge_child(scene.app.world(), part),
            None,
            "attaching CpuDeformBinding to split parent must clear UsdMeshSubsetPart overlay"
        );
        assert!(
            !scene
                .app
                .world()
                .resource::<EdgeOverlayCache>()
                .entity_meshes
                .contains_key(&part)
        );
        assert!(
            !scene
                .app
                .world()
                .resource::<EdgeOverlayCache>()
                .entity_segments
                .contains_key(&part)
        );
    }
    assert!(is_edge_visible(scene.app.world(), scene.static_sibling));
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        4
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .cached_meshes,
        1
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .len(),
        1
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 1);

    // 5. Detach both again so all 4 renderables hold live overlays, then trigger a real
    //    LiveStage subtree resync so native_animation::rebuild re-attaches CpuDeformBinding
    //    and sync_edge_overlays clears all deformed overlays with zero leaks.
    let _ = scene
        .app
        .world_mut()
        .entity_mut(scene.direct_cpu_skin)
        .take::<CpuDeformBinding>();
    let _ = scene
        .app
        .world_mut()
        .entity_mut(scene.split_cpu_skin_parent)
        .take::<CpuDeformBinding>();
    scene.app.update();
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        13
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 4);

    scene
        .app
        .world()
        .get_non_send::<LiveStage>()
        .expect("live stage present")
        .enqueue_resync("/RigRoot");
    scene.app.update();

    assert!(
        scene
            .app
            .world()
            .get::<CpuDeformBinding>(scene.direct_cpu_skin)
            .is_some(),
        "live resync must rebuild CpuDeformBinding on direct mesh"
    );
    assert!(
        scene
            .app
            .world()
            .get::<CpuDeformBinding>(scene.split_cpu_skin_parent)
            .is_some(),
        "live resync must rebuild CpuDeformBinding on split parent"
    );
    assert_eq!(edge_child(scene.app.world(), scene.direct_cpu_skin), None);
    let rebuilt_parts: Vec<Entity> = scene
        .app
        .world()
        .get::<Children>(scene.split_cpu_skin_parent)
        .into_iter()
        .flat_map(|children| children.iter())
        .filter(|&child| scene.app.world().get::<UsdMeshSubsetPart>(child).is_some())
        .collect();
    assert_eq!(rebuilt_parts.len(), 2);
    for part in rebuilt_parts {
        assert_eq!(edge_child(scene.app.world(), part), None);
    }
    assert!(is_edge_visible(scene.app.world(), scene.static_sibling));
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .total_segments,
        4
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayStats>()
            .cached_meshes,
        1
    );
    assert_eq!(
        scene
            .app
            .world()
            .resource::<EdgeOverlayCache>()
            .entity_meshes
            .len(),
        1
    );
    assert_eq!(overlay_entity_count(scene.app.world_mut()), 1);
}
