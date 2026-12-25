use super::edge::{EdgeOverlay, EdgeOverlayMaterial, mesh as edge_mesh};
use super::*;
use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
use bevy_glacial::prelude::{GizmoOptions, GroundGrid};
use usd_bevy::UsdPrimRef;
use viewport_protocol::RenderMode;

#[test]
fn gizmo_size_presets_share_one_logical_target_for_both_paths() {
    let mut app = App::new();
    app.init_resource::<ViewerSettingsState>()
        .init_resource::<GizmoOptions>()
        .add_systems(Update, sync_gizmo_size);
    for (level, expected) in [(1, 60.0), (2, 80.0), (10, 110.0), (6, 110.0)] {
        app.world_mut()
            .resource_mut::<ViewerSettingsState>()
            .set_gizmo_size_level(level);
        app.update();
        let size = app.world().resource::<GizmoOptions>().screen_size.unwrap();
        assert_eq!(size.target_css_pixels, expected);
        assert_eq!(size.content_css_height, 0.0);
    }
}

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

fn edge_child(world: &World, source: Entity) -> Option<Entity> {
    world
        .get::<Children>(source)?
        .iter()
        .find(|child| world.get::<EdgeOverlay>(*child).is_some())
}

#[test]
fn grid_visibility_reads_the_authoritative_renderer_configuration() {
    let mut app = App::new();
    app.insert_resource(DisplayToggles::default())
        .insert_resource(GroundGrid {
            visible: true,
            ..default()
        })
        .add_systems(Update, sync_ground_grid_visibility);

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .grid = false;
    app.update();

    assert!(!app.world().resource::<GroundGrid>().visible);
}

#[test]
fn render_mode_round_trip_updates_bevy_wireframe_without_touching_edges() {
    let mut app = App::new();
    app.insert_resource(DisplayToggles {
        renderer: RendererConfiguration {
            edges: true,
            ..default()
        },
        ..default()
    })
    .insert_resource(bevy::pbr::wireframe::WireframeConfig {
        global: false,
        ..default()
    })
    .add_systems(Update, apply_wireframe_toggle);

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Wireframe;
    app.update();
    assert!(
        app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );
    assert!(app.world().resource::<DisplayToggles>().renderer.edges);

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();
    assert!(
        !app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );
    assert!(app.world().resource::<DisplayToggles>().renderer.edges);
}

#[test]
fn full_renderer_configuration_matrix_preserves_each_independent_option() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles::default())
        .insert_resource(GroundGrid {
            visible: true,
            ..default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<ShadowProjectionState>()
        .insert_resource(bevy::pbr::wireframe::WireframeConfig::default())
        .add_systems(
            Update,
            (
                sync_ground_grid_visibility,
                capture_original_shadow_settings,
                apply_shadow_toggle,
                apply_wireframe_toggle,
                sync_edge_overlays,
            )
                .chain(),
        );

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));
    let source_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Triangle"), Mesh3d(source_mesh)))
        .id();
    let light = app
        .world_mut()
        .spawn(DirectionalLight {
            shadow_maps_enabled: true,
            ..default()
        })
        .id();

    app.update();

    for grid in [false, true] {
        for shadows in [false, true] {
            for edges in [false, true] {
                for render_mode in [RenderMode::Shaded, RenderMode::Wireframe] {
                    app.world_mut().resource_mut::<DisplayToggles>().renderer =
                        RendererConfiguration {
                            grid,
                            shadows,
                            edges,
                            render_mode,
                            preferred_fps: Some(60),
                            ..Default::default()
                        };
                    app.update();

                    assert_eq!(app.world().resource::<GroundGrid>().visible, grid);
                    assert_eq!(
                        app.world()
                            .get::<DirectionalLight>(light)
                            .unwrap()
                            .shadow_maps_enabled,
                        shadows
                    );
                    assert_eq!(
                        app.world()
                            .resource::<bevy::pbr::wireframe::WireframeConfig>()
                            .global,
                        render_mode == RenderMode::Wireframe
                    );
                    assert_eq!(app.world().resource::<EdgeOverlayStats>().enabled, edges);

                    if edges {
                        let child = edge_child(app.world(), source)
                            .expect("enabled edges must retain a cached overlay child");
                        assert_eq!(
                            app.world().get::<Visibility>(child),
                            Some(&Visibility::Inherited)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn edge_overlay_is_independent_from_wireframe_for_all_four_combinations() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles::default())
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .insert_resource(bevy::pbr::wireframe::WireframeConfig::default())
        .add_systems(Update, (apply_wireframe_toggle, sync_edge_overlays).chain());
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));
    let source_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Triangle"), Mesh3d(source_mesh)))
        .id();

    app.update();
    assert!(!app.world().resource::<EdgeOverlayStats>().enabled);
    assert_eq!(edge_child(app.world(), source), None);
    assert!(
        !app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .edges = true;
    app.update();
    let child = edge_child(app.world(), source).expect("edge pass should create a child mesh");
    assert_eq!(
        app.world().get::<Visibility>(child),
        Some(&Visibility::Inherited)
    );
    assert!(
        app.world()
            .get::<bevy::pbr::wireframe::NoWireframe>(child)
            .is_some()
    );
    assert!(
        !app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );
    let edge_mesh = app
        .world()
        .resource::<Assets<Mesh>>()
        .get(app.world().get::<Mesh3d>(child).unwrap().0.id())
        .expect("edge child must reference cached line geometry");
    assert_eq!(edge_mesh.primitive_topology(), PrimitiveTopology::LineList);
    assert_eq!(edge_mesh.indices().unwrap().len(), 6);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);

    app.world_mut().resource_mut::<DisplayToggles>().renderer = RendererConfiguration {
        edges: false,
        render_mode: RenderMode::Wireframe,
        ..Default::default()
    };
    app.update();
    assert_eq!(
        app.world().get::<Visibility>(child),
        Some(&Visibility::Hidden)
    );
    assert!(
        app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .edges = true;
    app.update();
    assert_eq!(
        app.world().get::<Visibility>(child),
        Some(&Visibility::Inherited)
    );
    assert!(
        app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 1);
}

#[test]
fn edge_mesh_deduplicates_shared_triangle_edges_and_rejects_points() {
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
    let edges = edge_mesh::build_edge_mesh(&quad).expect("triangle topology should produce edges");
    assert_eq!(edges.indices().unwrap().len(), 10);

    let points = Mesh::new(PrimitiveTopology::PointList, RenderAssetUsages::MAIN_WORLD);
    assert!(edge_mesh::build_edge_mesh(&points).is_none());
}

#[test]
fn feature_edges_overlay_suppresses_quad_diagonal_and_keeps_wireframe_off() {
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
                render_mode: RenderMode::UniformColor,
                ..Default::default()
            },
            ..Default::default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .insert_resource(bevy::pbr::wireframe::WireframeConfig::default())
        .add_systems(Update, (apply_wireframe_toggle, sync_edge_overlays).chain());

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));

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
    let source_mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(quad);
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Quad"), Mesh3d(source_mesh)))
        .id();

    app.update();

    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(stats.feature_edges_active);
    assert_eq!(stats.total_segments, 4);
    assert!(
        !app.world()
            .resource::<bevy::pbr::wireframe::WireframeConfig>()
            .global
    );

    let child = edge_child(app.world(), source).expect("feature edges must spawn overlay child");
    let edge_mesh = app
        .world()
        .resource::<Assets<Mesh>>()
        .get(app.world().get::<Mesh3d>(child).unwrap().0.id())
        .expect("feature edge child must reference line-list mesh");
    assert_eq!(edge_mesh.primitive_topology(), PrimitiveTopology::LineList);
    // 4 boundary edges = 8 indices (diagonal suppressed vs wireframe's 10).
    assert_eq!(edge_mesh.indices().unwrap().len(), 8);
    assert_eq!(stats.boundary_segments, 4);
    assert_eq!(stats.crease_segments, 0);
}

fn edge_cache_with_budget(max_segments: usize) -> EdgeOverlayCache {
    let mut cache = EdgeOverlayCache::default();
    cache.budget = edge::EdgeSegmentBudget::new(max_segments, 0.75, 0.05);
    cache
}

fn is_edge_visible(world: &World, source: Entity) -> bool {
    edge_child(world, source).is_some_and(|child| {
        world
            .get::<Visibility>(child)
            .is_some_and(|vis| *vis != Visibility::Hidden)
    })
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

    let mat_handle = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgba(0.12, 0.80, 1.0, 0.9),
            ..default()
        });
    app.insert_resource(EdgeOverlayMaterial(mat_handle.clone()));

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
        .get(&mat_handle)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!((alpha - 0.9).abs() < 1e-3);

    // Flipping policy to Adaptive without touching Mesh3d must immediately
    // engage the tight budget and dim the overlay material.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = viewport_protocol::QualityPolicy::Adaptive;
    app.update();

    let adaptive_stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(adaptive_stats.grouped_outline_fallback);
    assert!(adaptive_stats.total_segments <= 3);
    let adaptive_alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&mat_handle)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!(adaptive_alpha < 0.9 - 1e-3);
}

#[test]
fn feature_edges_react_dynamically_to_hover_and_selection_without_mesh_changes() {
    use crate::viewport::navigation::selection::SelectionBaseMaterial;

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
        // 3 triangles = 9 segments > 6-segment cap: unpinned meshes enter
        // grouped fallback (0 admitted) until hovered or selected.
        .insert_resource(edge_cache_with_budget(6))
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<HoveredTarget>()
        .add_systems(Update, sync_edge_overlays);

    let mat_handle = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(mat_handle.clone()));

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
        .spawn((UsdPrimRef::new("/B"), Mesh3d(tri_handle.clone())))
        .id();
    let third = app
        .world_mut()
        .spawn((UsdPrimRef::new("/C"), Mesh3d(tri_handle)))
        .id();

    // Frame 1: unpinned under tight cap -> all three evicted.
    app.update();
    let frame1 = *app.world().resource::<EdgeOverlayStats>();
    assert!(frame1.grouped_outline_fallback);
    assert_eq!(frame1.total_segments, 0);
    assert!(!is_edge_visible(app.world(), first));
    assert!(!is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));

    // Frame 2: hover /C without touching Mesh3d -> /C promoted solely via hovered_changed.
    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(viewport_protocol::SceneAnchor::active_session("/C"));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 3);
    assert!(is_edge_visible(app.world(), third));
    assert!(!is_edge_visible(app.world(), first));

    // Frame 3: keep HoveredTarget unchanged and select /A -> promoted solely via added_selection.
    app.world_mut()
        .entity_mut(first)
        .insert(SelectionBaseMaterial(mat_handle.clone()));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), third));
    assert!(!is_edge_visible(app.world(), second));

    // Frame 4: clear hover and select /B so both /A and /B are selected.
    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    app.world_mut()
        .entity_mut(second)
        .insert(SelectionBaseMaterial(mat_handle));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));

    // Frame 5: batch-deselect both /A and /B in the same frame -> both demoted via removed_selection.
    app.world_mut()
        .entity_mut(first)
        .remove::<SelectionBaseMaterial>();
    app.world_mut()
        .entity_mut(second)
        .remove::<SelectionBaseMaterial>();
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 0);
    assert!(!is_edge_visible(app.world(), first));
    assert!(!is_edge_visible(app.world(), second));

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

    let mat_handle = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgba(0.12, 0.80, 1.0, 0.9),
            ..default()
        });
    app.insert_resource(EdgeOverlayMaterial(mat_handle.clone()));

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
                    upload_duration_ms: None,
                    rendered_triangles: 100_000,
                    draw_calls: 200,
                    condition: FrameSampleCondition::SteadyState,
                },
                start + Duration::from_millis(step * 20),
            );
        }
        assert!(gov.edge_budget_scale() < 1.0);
    }

    // Frame 2: budget_scale_changed must shrink admitted overlays without mesh changes.
    app.update();
    let degraded = *app.world().resource::<EdgeOverlayStats>();
    assert!(degraded.grouped_outline_fallback);
    assert_eq!(degraded.total_segments, 0);
    assert!(!is_edge_visible(app.world(), first));
    assert!(!is_edge_visible(app.world(), second));
    let alpha = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&mat_handle)
        .unwrap()
        .base_color
        .to_srgba()
        .alpha;
    assert!(alpha < 0.9 - 1e-3);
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
fn disabled_edges_do_zero_extraction_or_overlay_work_when_source_mesh_changes() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles::default())
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<ChangedOverlayMeshes>()
        .add_systems(
            Update,
            (sync_edge_overlays, record_changed_overlay_meshes).chain(),
        );

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));

    let mesh_a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let mesh_b = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/A"), Mesh3d(mesh_a)))
        .id();

    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 0);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 0);
    assert_eq!(edge_child(app.world(), source), None);

    // Replace source mesh while edges remain disabled: still zero builds, zero cache entries, and zero overlays.
    app.world_mut().entity_mut(source).insert(Mesh3d(mesh_b));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().mesh_builds, 0);
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 0);
    assert_eq!(edge_child(app.world(), source), None);
    assert!(app.world().resource::<ChangedOverlayMeshes>().0.is_empty());
}

#[test]
fn changing_one_source_mesh_does_not_mark_unrelated_overlays_changed() {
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

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(material));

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
        .spawn((UsdPrimRef::new("/A"), Mesh3d(tri_a)))
        .id();
    let source_b = app
        .world_mut()
        .spawn((UsdPrimRef::new("/B"), Mesh3d(tri_b)))
        .id();

    // Frame 1: initial spawn creates overlays for both A and B.
    app.update();
    let overlay_a = edge_child(app.world(), source_a).expect("overlay A spawned");
    let overlay_b = edge_child(app.world(), source_b).expect("overlay B spawned");
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 6);

    // Frame 2: steady frame clears Changed<Mesh3d> on both overlays.
    app.update();
    assert!(app.world().resource::<ChangedOverlayMeshes>().0.is_empty());

    // Frame 3: replace only source A's mesh; overlay A updates, overlay B must NOT be marked Changed.
    app.world_mut().entity_mut(source_a).insert(Mesh3d(quad_a));
    app.update();
    let changed = &app.world().resource::<ChangedOverlayMeshes>().0;
    assert_eq!(changed, &vec![overlay_a]);
    assert!(!changed.contains(&overlay_b));
    assert_eq!(app.world().resource::<EdgeOverlayStats>().total_segments, 7);
}

#[test]
fn mode_and_crease_changes_evict_prior_variant_entries_and_replace_mesh_clears_old_entry() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles {
            renderer: RendererConfiguration {
                edges: true,
                feature_edges: false,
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

    let tri_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(triangle_mesh());
    let quad_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Part"), Mesh3d(tri_handle)))
        .id();

    // Frame 1: Wireframe caches 1 entry.
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);

    // Switch to Feature(30): old Wireframe variant is evicted; still only 1 cached mesh.
    app.world_mut().resource_mut::<DisplayToggles>().renderer = RendererConfiguration {
        edges: false,
        feature_edges: true,
        feature_edge_crease_angle_deg: 30,
        ..Default::default()
    };
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);

    // Sweep several crease angles: cache must never accumulate stale variant handles.
    for angle in [45u8, 60, 75, 90] {
        app.world_mut()
            .resource_mut::<DisplayToggles>()
            .renderer
            .feature_edge_crease_angle_deg = angle;
        app.update();
        assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);
    }

    // Replacing the source mesh evicts the replaced mesh entry instead of growing the cache.
    app.world_mut()
        .entity_mut(source)
        .insert(Mesh3d(quad_handle));
    app.update();
    assert_eq!(app.world().resource::<EdgeOverlayStats>().cached_meshes, 1);
}

#[test]
fn budget_tie_breaking_is_deterministic_across_selection_archetype_changes() {
    use crate::viewport::navigation::selection::SelectionBaseMaterial;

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

    let mat_handle = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(EdgeOverlayMaterial(mat_handle.clone()));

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
            .insert(SelectionBaseMaterial(mat_handle.clone()));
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
        .insert(SelectionBaseMaterial(mat_handle));
    app.update();

    // Stable entity-bit tie-breaking must admit the exact same pair [first, second].
    assert!(is_edge_visible(app.world(), first));
    assert!(is_edge_visible(app.world(), second));
    assert!(!is_edge_visible(app.world(), third));
}
