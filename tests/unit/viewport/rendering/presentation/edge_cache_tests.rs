use std::f32::consts::{PI, TAU};

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, PrimitiveTopology};
use viewport_protocol::RendererConfiguration;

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

#[test]
fn closed_smooth_sphere_negative_extraction_is_cached_across_repeated_hover_changes() {
    let mut cache = EdgeOverlayCache::default();
    cache.budget = EdgeSegmentBudget::new(3, 0.75, 0.05);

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

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));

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

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));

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
