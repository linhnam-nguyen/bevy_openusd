use super::edge::{EdgeOverlay, mesh as edge_mesh};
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
        .add_systems(Startup, init_edge_overlay_material)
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
        .add_systems(Startup, init_edge_overlay_material)
        .add_systems(Update, (apply_wireframe_toggle, sync_edge_overlays).chain());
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
        .add_systems(Startup, init_edge_overlay_material)
        .add_systems(Update, (apply_wireframe_toggle, sync_edge_overlays).chain());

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
        .add_systems(Startup, init_edge_overlay_material)
        .add_systems(
            Update,
            (sync_edge_overlays, record_changed_overlay_meshes).chain(),
        );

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
        .add_systems(Startup, init_edge_overlay_material)
        .add_systems(
            Update,
            (sync_edge_overlays, record_changed_overlay_meshes).chain(),
        );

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
        .add_systems(Startup, init_edge_overlay_material)
        .add_systems(Update, sync_edge_overlays);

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
fn adaptive_shadow_governor_scales_and_restores_exact_baseline_without_altering_toggles() {
    use std::time::{Duration, Instant};

    use crate::viewport::rendering::governor::{
        FrameSampleCondition, GovernorFrameSample, ViewQualityGovernor,
    };

    let mut app = App::new();
    app.insert_resource(DisplayToggles {
        renderer: RendererConfiguration {
            shadows: true,
            quality_policy: QualityPolicy::Adaptive,
            quality_floor: viewport_protocol::QualityFloor::Low,
            ..Default::default()
        },
        ..Default::default()
    })
    .insert_resource(ShadowProjectionState::default())
    .insert_resource(bevy::light::DirectionalLightShadowMap { size: 2048 })
    .insert_resource(ViewQualityGovernor::default())
    .add_systems(
        Update,
        (
            capture_original_shadow_settings,
            apply_shadow_toggle,
            sync_shadow_cascade_distance,
        )
            .chain(),
    );

    let baseline_cascades: bevy::light::CascadeShadowConfig =
        bevy::light::CascadeShadowConfigBuilder {
            num_cascades: 4,
            first_cascade_far_bound: 10.0,
            minimum_distance: 0.1,
            overlap_proportion: 0.2,
            maximum_distance: 200.0,
        }
        .into();
    let dir_light = app
        .world_mut()
        .spawn((
            DirectionalLight {
                shadow_maps_enabled: true,
                ..default()
            },
            baseline_cascades.clone(),
        ))
        .id();
    let spot_light = app
        .world_mut()
        .spawn(SpotLight {
            shadow_maps_enabled: true,
            ..default()
        })
        .id();

    app.world_mut()
        .resource_mut::<ViewQualityGovernor>()
        .sync_configuration(
            QualityPolicy::Adaptive,
            viewport_protocol::QualityFloor::Low,
        );

    // Frame 1 (Full tier): exact baseline preserved.
    app.update();
    assert_eq!(
        app.world()
            .get::<bevy::light::CascadeShadowConfig>(dir_light)
            .unwrap()
            .bounds
            .len(),
        4
    );
    assert_eq!(
        app.world()
            .resource::<bevy::light::DirectionalLightShadowMap>()
            .size,
        2048
    );

    // Upload bottleneck must leave shadows completely at baseline.
    let mut now = Instant::now();
    {
        let mut gov = app.world_mut().resource_mut::<ViewQualityGovernor>();
        for _ in 0..18 {
            let _ = gov.observe(
                GovernorFrameSample {
                    epoch: 0,
                    target_frame_ms: 16.666,
                    cpu_duration_ms: 25.0,
                    gpu_duration_ms: Some(5.0),
                    gpu_timing_available: true,
                    upload_duration_ms: Some(18.0),
                    submitted_draw_batches: Some(200),
                    submitted_triangles: Some(100_000),
                    draw_counters_complete: true,
                    includes_gpu_indirect_culling: false,
                    condition: FrameSampleCondition::SteadyState,
                },
                now,
            );
            now += Duration::from_millis(60);
        }
    }
    app.update();
    assert_eq!(
        app.world()
            .get::<bevy::light::CascadeShadowConfig>(dir_light)
            .unwrap()
            .bounds
            .len(),
        4
    );
    assert_eq!(
        app.world()
            .resource::<bevy::light::DirectionalLightShadowMap>()
            .size,
        2048
    );

    // GpuGeometry pressure at Medium/Low reduces cascades, distance, and shadow map size,
    // and marks active SpotLight changed while leaving toggles & OriginalShadowEnabled intact.
    let before_tick = app.world().read_change_tick();
    {
        let mut gov = app.world_mut().resource_mut::<ViewQualityGovernor>();
        for _ in 0..18 {
            let _ = gov.observe(
                GovernorFrameSample {
                    epoch: 0,
                    target_frame_ms: 16.666,
                    cpu_duration_ms: 8.0,
                    gpu_duration_ms: Some(32.0),
                    gpu_timing_available: true,
                    upload_duration_ms: None,
                    submitted_draw_batches: Some(3_000),
                    submitted_triangles: Some(1_000_000),
                    draw_counters_complete: true,
                    includes_gpu_indirect_culling: false,
                    condition: FrameSampleCondition::SteadyState,
                },
                now,
            );
            now += Duration::from_millis(60);
        }
    }
    app.update();
    let adapted_cascades = app
        .world()
        .get::<bevy::light::CascadeShadowConfig>(dir_light)
        .unwrap();
    assert!(adapted_cascades.bounds.len() < 4);
    assert!(adapted_cascades.bounds.last().copied().unwrap() < 200.0);
    let adapted_map_size = app
        .world()
        .resource::<bevy::light::DirectionalLightShadowMap>()
        .size;
    assert!(adapted_map_size < 2048);
    assert!(adapted_map_size.is_power_of_two());
    assert!(app.world().resource::<DisplayToggles>().renderer.shadows);
    assert_eq!(
        app.world()
            .get::<OriginalShadowEnabled>(dir_light)
            .map(|authored| authored.0),
        Some(true)
    );
    let after_tick = app.world().read_change_tick();
    let spot_ticks = app
        .world()
        .entity(spot_light)
        .get_change_ticks::<SpotLight>()
        .unwrap();
    assert!(
        spot_ticks.is_changed(before_tick, after_tick),
        "changing DirectionalLightShadowMap.size must mark active SpotLight changed"
    );

    // Returning to Fixed restores exact baseline cascades, distance, and shadow map size.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = QualityPolicy::Fixed;
    app.world_mut()
        .resource_mut::<ViewQualityGovernor>()
        .sync_configuration(QualityPolicy::Fixed, viewport_protocol::QualityFloor::Low);
    app.update();
    let restored = app
        .world()
        .get::<bevy::light::CascadeShadowConfig>(dir_light)
        .unwrap();
    assert_eq!(restored.bounds.len(), 4);
    assert!((restored.bounds.last().copied().unwrap() - 200.0).abs() < 1e-3);
    assert_eq!(
        app.world()
            .resource::<bevy::light::DirectionalLightShadowMap>()
            .size,
        2048
    );

    // When user shadows toggle is false, Adaptive mode must not enable shadows or shrink map size.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .shadows = false;
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = QualityPolicy::Adaptive;
    app.world_mut()
        .resource_mut::<ViewQualityGovernor>()
        .sync_configuration(
            QualityPolicy::Adaptive,
            viewport_protocol::QualityFloor::Low,
        );
    {
        let mut gov = app.world_mut().resource_mut::<ViewQualityGovernor>();
        for _ in 0..18 {
            let _ = gov.observe(
                GovernorFrameSample {
                    epoch: 0,
                    target_frame_ms: 16.666,
                    cpu_duration_ms: 8.0,
                    gpu_duration_ms: Some(32.0),
                    gpu_timing_available: true,
                    upload_duration_ms: None,
                    submitted_draw_batches: Some(3_000),
                    submitted_triangles: Some(1_000_000),
                    draw_counters_complete: true,
                    includes_gpu_indirect_culling: false,
                    condition: FrameSampleCondition::SteadyState,
                },
                now,
            );
            now += Duration::from_millis(60);
        }
    }
    app.update();
    assert!(
        !app.world()
            .get::<DirectionalLight>(dir_light)
            .unwrap()
            .shadow_maps_enabled
    );
    assert_eq!(
        app.world()
            .resource::<bevy::light::DirectionalLightShadowMap>()
            .size,
        2048
    );
    assert_eq!(
        app.world()
            .get::<bevy::light::CascadeShadowConfig>(dir_light)
            .unwrap()
            .bounds
            .len(),
        4
    );
}

#[test]
fn bridge_renderer_configuration_round_trip_drives_edge_stats_and_quality_governor() {
    use std::time::{Duration, Instant};

    use viewport_protocol::{QualityFloor, ViewportCommand};

    use crate::animation::UsdStageTime;
    use crate::api::{ViewportBridgePlugin, ViewportReadModelState};
    use crate::diagnostics::performance::{RendererCounters, collect_renderer_counters_system};
    use crate::physics::PhysicsActive;
    use crate::viewport::navigation::camera::{CameraMount, CameraOrientationState, FlyTo};
    use crate::viewport::rendering::governor::{
        AdaptiveQualityDirectives, FrameSampleCondition, GovernorFrameSample, ViewQualityGovernor,
    };
    use crate::viewport::rendering::sampling::{
        DlssCameraActivation, DlssCapability, SamplingCoordinatorState,
    };
    use crate::viewport::rendering::scene::SelectedPrim;
    use crate::viewport::stage::{LoaderTuning, ReloadRequest, Spawned, StageInfo};

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .add_plugins(ViewportBridgePlugin)
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_resource::<usd_bevy::PendingStageChanges>()
        .init_resource::<ReloadRequest>()
        .init_resource::<SelectedPrim>()
        .init_resource::<SamplingCoordinatorState>()
        .init_resource::<DlssCapability>()
        .init_resource::<DlssCameraActivation>()
        .init_resource::<CameraMount>()
        .init_resource::<CameraOrientationState>()
        .init_resource::<FlyTo>()
        .init_resource::<UsdStageTime>()
        .init_resource::<DisplayToggles>()
        .init_resource::<LoaderTuning>()
        .init_resource::<PhysicsActive>()
        .init_resource::<Spawned>()
        .insert_resource(StageInfo {
            path: "fixtures/spinner.usda".to_owned(),
            ..default()
        })
        .init_resource::<EdgeOverlayCache>()
        .init_resource::<EdgeOverlayStats>()
        .init_resource::<RendererCounters>()
        .init_resource::<ViewQualityGovernor>()
        .add_systems(Startup, init_edge_overlay_material)
        .add_systems(
            Update,
            sync_edge_overlays.after(crate::viewport::ViewportFrameSet::ApplyCommands),
        )
        .add_systems(Last, collect_renderer_counters_system);

    let quad_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(quad_mesh());
    let source = app
        .world_mut()
        .spawn((UsdPrimRef::new("/Panel"), Mesh3d(quad_handle)))
        .id();

    let desired = RendererConfiguration {
        feature_edges: true,
        feature_edge_crease_angle_deg: 60,
        quality_policy: QualityPolicy::Adaptive,
        quality_floor: QualityFloor::Low,
        ..Default::default()
    };
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetRendererConfiguration {
            configuration: desired,
        },
    );
    app.update();

    assert_eq!(app.world().resource::<DisplayToggles>().renderer, desired);
    assert_eq!(
        app.world()
            .resource::<ViewportReadModelState>()
            .snapshot()
            .expect("authoritative snapshot must be reduced")
            .presentation
            .renderer,
        desired
    );
    let stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(stats.enabled);
    assert!(stats.feature_edges_active);
    assert_eq!(stats.total_segments, 4);
    assert!(edge_child(app.world(), source).is_some());

    // Drive slow samples after collect_renderer_counters_system synced Adaptive + Low floor.
    let mut now = Instant::now();
    {
        let mut governor = app.world_mut().resource_mut::<ViewQualityGovernor>();
        for _ in 0..18 {
            let _ = governor.observe(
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
                now,
            );
            now += Duration::from_millis(60);
        }
    }
    assert!(
        app.world()
            .resource::<ViewQualityGovernor>()
            .directives()
            .edge_budget_scale
            < 1.0
    );

    // Switching to Wireframe + Fixed suppresses Feature edges & restores baseline governor directives.
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetRendererConfiguration {
            configuration: RendererConfiguration {
                render_mode: RenderMode::Wireframe,
                quality_policy: QualityPolicy::Fixed,
                ..desired
            },
        },
    );
    app.update();
    assert!(!app.world().resource::<EdgeOverlayStats>().enabled);
    assert!(
        !app.world()
            .resource::<EdgeOverlayStats>()
            .feature_edges_active
    );
    assert_eq!(
        app.world().resource::<ViewQualityGovernor>().directives(),
        AdaptiveQualityDirectives::baseline()
    );
}
