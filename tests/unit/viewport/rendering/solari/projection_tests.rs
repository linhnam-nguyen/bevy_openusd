#[cfg(feature = "solari")]
use super::projection::test_support::SolariProjectionStats;
#[cfg(feature = "solari")]
use super::*;
#[cfg(feature = "solari")]
use crate::viewport::rendering::scene::visualization::DisplayToggles;
#[cfg(feature = "solari")]
use bevy::mesh::PrimitiveTopology;
#[cfg(feature = "solari")]
use usd_bevy::{MeshProjectionConsumers, RenderProjectionDirtySet, UsdPrimRef};

#[cfg(feature = "solari")]
#[test]
fn supported_usd_meshes_get_raytracing_markers_without_material_mutation() {
    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(
        Sphere::new(0.5)
            .mesh()
            .build()
            .with_generated_tangents()
            .expect("test sphere must provide generated tangents"),
    );
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Supported"),
            Mesh3d(mesh.clone()),
            MeshMaterial3d(material.clone()),
        ))
        .id();
    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: true,
    })
    .init_resource::<SolariProjectionState>()
    .init_resource::<SolariProjectionDiagnostics>()
    .insert_resource(DisplayToggles {
        renderer: viewport_protocol::RendererConfiguration {
            render_mode: viewport_protocol::RenderMode::RayTraced,
            ..Default::default()
        },
        ..Default::default()
    })
    .add_systems(Update, sync_solari_usd_projection);

    app.update();

    assert_eq!(app.world().get::<Mesh3d>(entity).unwrap().0, mesh);
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        material
    );
    assert_eq!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(entity)
            .unwrap()
            .0,
        mesh
    );
}

#[cfg(feature = "solari")]
#[test]
fn unsupported_usd_projection_is_diagnosed_and_never_marked_for_raytracing() {
    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::new(
            PrimitiveTopology::PointList,
            bevy::asset::RenderAssetUsages::MAIN_WORLD,
        ));
    let entity = app
        .world_mut()
        .spawn((UsdPrimRef::new("/World/Points"), Mesh3d(mesh)))
        .id();
    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: true,
    })
    .init_resource::<SolariProjectionState>()
    .insert_resource(DisplayToggles {
        renderer: viewport_protocol::RendererConfiguration {
            render_mode: viewport_protocol::RenderMode::RayTraced,
            ..Default::default()
        },
        ..Default::default()
    })
    .init_resource::<SolariProjectionDiagnostics>()
    .add_systems(Update, sync_solari_usd_projection);

    app.update();

    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(entity)
            .is_none()
    );
    assert_eq!(
        app.world()
            .resource::<SolariProjectionDiagnostics>()
            .unsupported_meshes,
        1
    );
    assert!(!app.world().resource::<SolariCapability>().scene_eligible);
}

#[cfg(feature = "solari")]
#[test]
fn shaded_idle_does_not_repeat_full_projection_scan() {
    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(
        Sphere::new(0.5)
            .mesh()
            .build()
            .with_generated_tangents()
            .expect("test sphere must provide generated tangents"),
    );
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.world_mut().spawn((
        UsdPrimRef::new("/World/Idle"),
        Mesh3d(mesh),
        MeshMaterial3d(material),
    ));
    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: false,
    })
    .insert_resource(DisplayToggles::default())
    .init_resource::<SolariProjectionDiagnostics>()
    .init_resource::<SolariProjectionState>()
    .init_resource::<SolariProjectionStats>()
    .add_systems(
        Update,
        projection::test_support::sync_solari_usd_projection_counted,
    );

    app.update();
    assert_eq!(
        app.world().resource::<SolariProjectionStats>().full_scans,
        1
    );
    app.update();

    let stats = app.world().resource::<SolariProjectionStats>();
    assert_eq!(stats.full_scans, 1);
    assert_eq!(stats.incremental_entities, 0);
}

#[cfg(feature = "solari")]
#[test]
fn stable_ray_traced_does_not_repeat_full_projection_scan() {
    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(
        Sphere::new(0.5)
            .mesh()
            .build()
            .with_generated_tangents()
            .expect("test sphere must provide generated tangents"),
    );
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/RayTraced"),
            Mesh3d(mesh),
            MeshMaterial3d(material),
        ))
        .id();
    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: false,
    })
    .insert_resource(DisplayToggles {
        renderer: viewport_protocol::RendererConfiguration {
            render_mode: viewport_protocol::RenderMode::RayTraced,
            ..Default::default()
        },
        ..Default::default()
    })
    .init_resource::<SolariProjectionDiagnostics>()
    .init_resource::<SolariProjectionState>()
    .init_resource::<SolariProjectionStats>()
    .add_systems(
        Update,
        projection::test_support::sync_solari_usd_projection_counted,
    );

    app.update();
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(entity)
            .is_some()
    );
    app.update();

    let stats = app.world().resource::<SolariProjectionStats>();
    assert_eq!(stats.full_scans, 1);
    assert_eq!(stats.incremental_entities, 0);
}

#[cfg(feature = "solari")]
#[test]
fn explicit_dirty_entity_is_processed_incrementally() {
    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let first_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Sphere::new(0.5).mesh().build());
    let first_material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Dirty"),
            Mesh3d(first_mesh),
            MeshMaterial3d(first_material),
        ))
        .id();
    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: false,
    })
    .insert_resource(DisplayToggles::default())
    .init_resource::<SolariProjectionDiagnostics>()
    .init_resource::<SolariProjectionState>()
    .init_resource::<SolariProjectionStats>()
    .init_resource::<RenderProjectionDirtySet>()
    .init_resource::<MeshProjectionConsumers>()
    .add_systems(
        Update,
        projection::test_support::sync_solari_usd_projection_counted,
    );

    app.update();
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Sphere::new(0.75).mesh().build());
    app.world_mut()
        .entity_mut(entity)
        .insert(Mesh3d(replacement.clone()));
    app.world_mut()
        .resource_mut::<MeshProjectionConsumers>()
        .track(entity, replacement.id());
    app.world_mut()
        .resource_mut::<RenderProjectionDirtySet>()
        .mark(entity);
    app.update();

    let stats = app.world().resource::<SolariProjectionStats>();
    assert_eq!(stats.full_scans, 1);
    assert_eq!(stats.incremental_entities, 1);
}

#[cfg(feature = "solari")]
#[test]
fn unchanged_large_scene_processes_zero_projection_entities_on_idle() {
    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Sphere::new(0.5).mesh().build());
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    for index in 0..100_000 {
        app.world_mut().spawn((
            UsdPrimRef::new(format!("/World/Idle{index}")),
            Mesh3d(mesh.clone()),
            MeshMaterial3d(material.clone()),
        ));
    }
    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: false,
    })
    .insert_resource(DisplayToggles::default())
    .insert_resource(SolariProjectionState::initialized_for_test())
    .init_resource::<SolariProjectionDiagnostics>()
    .init_resource::<SolariProjectionStats>()
    .init_resource::<RenderProjectionDirtySet>()
    .init_resource::<MeshProjectionConsumers>()
    .add_systems(
        Update,
        projection::test_support::sync_solari_usd_projection_counted,
    );

    app.update();

    let stats = app.world().resource::<SolariProjectionStats>();
    assert_eq!(stats.full_scans, 0);
    assert_eq!(stats.incremental_entities, 0);
    assert_eq!(
        app.world_mut()
            .resource_mut::<RenderProjectionDirtySet>()
            .take()
            .len(),
        0
    );
}

#[cfg(feature = "solari")]
#[test]
fn presentation_visual_compatibility_suspends_and_restores_solari_projection_and_camera() {
    use crate::viewport::presentation::PresentationVisualCompatibility;
    use bevy::core_pipeline::prepass::{DeferredPrepass, DepthPrepass, MotionVectorPrepass};

    let mut app = App::new();
    app.add_message::<bevy::asset::AssetEvent<Mesh>>();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(
        Sphere::new(0.5)
            .mesh()
            .build()
            .with_generated_tangents()
            .expect("test sphere must provide generated tangents"),
    );
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let usd_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Supported"),
            Mesh3d(mesh.clone()),
            MeshMaterial3d(material.clone()),
        ))
        .id();
    let proof_entity = app
        .world_mut()
        .spawn((
            proof::SolariProofMesh,
            Mesh3d(mesh),
            MeshMaterial3d(material),
        ))
        .id();
    let camera_entity = app.world_mut().spawn(Camera3d::default()).id();

    app.insert_resource(SolariCapability {
        compiled: true,
        device_supported: true,
        scene_eligible: true,
    })
    .init_resource::<SolariProjectionState>()
    .init_resource::<SolariProjectionDiagnostics>()
    .init_resource::<PresentationVisualCompatibility>()
    .insert_resource(DisplayToggles {
        renderer: viewport_protocol::RendererConfiguration {
            render_mode: viewport_protocol::RenderMode::RayTraced,
            ..Default::default()
        },
        ..Default::default()
    })
    .add_systems(
        Update,
        (
            sync_solari_usd_projection,
            sync_solari_proof_meshes,
            sync_solari_camera,
        )
            .chain(),
    );

    // 1. Active RayTraced without presentation block -> Solari markers and lighting attached.
    app.update();
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(usd_entity)
            .is_some(),
        "eligible USD mesh must receive RaytracingMesh3d when unblocked"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(proof_entity)
            .is_some(),
        "Solari proof mesh must receive RaytracingMesh3d when unblocked"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::SolariLighting>(camera_entity)
            .is_some(),
        "Camera3d must receive SolariLighting when unblocked"
    );

    // 2. Blocking Solari via PresentationVisualCompatibility removes RaytracingMesh3d
    // and SolariLighting (+ prepasses) without mutating DisplayToggles.render_mode.
    app.world_mut()
        .resource_mut::<PresentationVisualCompatibility>()
        .block_solari_ray_tracing = true;
    app.update();
    assert_eq!(
        app.world()
            .resource::<DisplayToggles>()
            .renderer
            .render_mode,
        viewport_protocol::RenderMode::RayTraced,
        "blocking Solari must preserve the user's configured render mode"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(usd_entity)
            .is_none(),
        "USD mesh RaytracingMesh3d must be removed while Solari is blocked"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(proof_entity)
            .is_none(),
        "proof mesh RaytracingMesh3d must be removed while Solari is blocked"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::SolariLighting>(camera_entity)
            .is_none(),
        "Camera3d SolariLighting must be removed while Solari is blocked"
    );
    assert!(app.world().get::<DeferredPrepass>(camera_entity).is_none());
    assert!(app.world().get::<DepthPrepass>(camera_entity).is_none());
    assert!(
        app.world()
            .get::<MotionVectorPrepass>(camera_entity)
            .is_none()
    );

    // 3. Clearing block_solari_ray_tracing restores both RaytracingMesh3d and SolariLighting.
    app.world_mut()
        .resource_mut::<PresentationVisualCompatibility>()
        .block_solari_ray_tracing = false;
    app.update();
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(usd_entity)
            .is_some(),
        "USD mesh RaytracingMesh3d must be restored after clearing block"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::RaytracingMesh3d>(proof_entity)
            .is_some(),
        "proof mesh RaytracingMesh3d must be restored after clearing block"
    );
    assert!(
        app.world()
            .get::<bevy::solari::prelude::SolariLighting>(camera_entity)
            .is_some(),
        "Camera3d SolariLighting must be restored after clearing block"
    );
}
