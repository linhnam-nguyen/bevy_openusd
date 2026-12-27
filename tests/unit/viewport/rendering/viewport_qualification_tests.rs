#[path = "runtime_qualification_baseline.rs"]
mod runtime_qualification_baseline;

use std::collections::HashMap;
use std::sync::Arc;

use bevy::asset::{AssetPlugin, RenderAssetUsages};
use bevy::camera::visibility::RenderLayers;
use bevy::camera::{Camera, Camera3d, PerspectiveProjection, Projection, Viewport};
use bevy::core_pipeline::prepass::DepthPrepass;
use bevy::mesh::PrimitiveTopology;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use bevy::render::occlusion_culling::OcclusionCulling;
use usd_bevy::UsdPrimRef;
use usd_bevy::route::material::ProjectedSourceMaterial;
use viewport_protocol::viewport::interaction::CropBoxPose;
use viewport_protocol::{
    CameraProjectionMode, ColorRgb8, HierarchyNodeId, HierarchyNodeKind, HierarchyNodeReadModel,
    HierarchyReadModel, HierarchySource, HierarchyVisibilityState, RenderMode, SceneAnchor,
    SelectionReadModel, ViewportCommand, ViewportEvent,
};

use crate::animation::UsdStageTime;
use crate::api::{ViewportBridgePlugin, ViewportCommandInbox, ViewportEventOutbox};
use crate::physics::PhysicsActive;
use crate::viewport::navigation::camera::{
    ArcballCamera, CameraMount, CameraNavigationConfig, CameraOrientationState,
    CameraProjectionMemory, FlyTo, apply_rig, default_pan_orbit_camera, projection_mode,
};
use crate::viewport::navigation::section_box::clipping::{
    InspectionTransparency, inspection_material_supported, register_surface_observers,
};
use crate::viewport::navigation::section_box::crop::ViewportCrop;
use crate::viewport::navigation::section_box::{
    SectionBoxClipPlanes, SectionBoxState, SectionClipDiagnostics, SectionClipMaterial,
    SectionClipProjectionState, sync_section_box_clipping,
};
use crate::viewport::navigation::selection::{
    HoverColorMaterial, HoveredTarget, SelectedPrim, SelectedRenderableProjection, SelectedTargets,
    SelectionColorMaterial, SelectionColorOverride, SelectionColorOverrideState,
    register_selection_projection_observers, sync_selected_renderable_projection,
    sync_selection_color_overrides,
};
use crate::viewport::presentation::{OverlaysPlugin, UniformRenderMaterial};
use crate::viewport::rendering::sampling::{
    DlssCameraActivation, DlssCapability, SamplingCoordinatorState,
};
use crate::viewport::rendering::scene::visualization::{DisplayToggles, ViewerSettingsState};
use crate::viewport::rendering::scene::{
    ActiveHierarchyProvider, CurrentHierarchyProjection, HierarchyPageIndex,
    HierarchyVisibilityIndex, HierarchyVisibilityTarget, SceneAnchorIndex,
};
use crate::viewport::stage::{LoaderTuning, ReloadRequest, Spawned, StageInfo};

fn clipping_fixture(
    section_enabled: bool,
    section_scale: f32,
) -> (App, Entity, Handle<StandardMaterial>) {
    let mut app = App::new();
    let mut section = SectionBoxState::default();
    if section_enabled {
        let transform = Transform::from_scale(Vec3::splat(section_scale));
        section.enabled = true;
        section.visible = true;
        section.transform = transform;
        section.clip_planes = SectionBoxClipPlanes::from_transform(transform);
    }
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .insert_resource(section)
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .add_systems(Update, sync_section_box_clipping);
    register_surface_observers(&mut app);

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[-2.5, 0.0, 0.0], [2.5, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    let mesh_handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh_handle),
            GlobalTransform::IDENTITY,
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            UsdPrimRef {
                path: "/World/Qualified".to_owned(),
            },
        ))
        .id();
    (app, entity, source)
}

fn hierarchy_bridge_app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ViewportBridgePlugin));
    app.init_resource::<usd_bevy::PendingStageChanges>();
    app.init_resource::<Spawned>();
    app.init_resource::<StageInfo>();
    app.init_resource::<SelectedPrim>();
    app.init_resource::<CameraMount>();
    app.init_resource::<CameraOrientationState>();
    app.init_resource::<FlyTo>();
    app.init_resource::<UsdStageTime>();
    app.init_resource::<DisplayToggles>();
    app.init_resource::<LoaderTuning>();
    app.init_resource::<PhysicsActive>();
    app.init_resource::<ReloadRequest>();
    app.init_resource::<DlssCapability>();
    app.init_resource::<SamplingCoordinatorState>();
    app.init_resource::<DlssCameraActivation>();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    app
}

fn drain_events(app: &mut App) -> Vec<viewport_protocol::ViewportEventEnvelope> {
    std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop()).collect()
}

#[test]
fn ortho_projection_roundtrip_and_hierarchy_visibility_commands_stay_consistent() {
    let camera = Camera {
        is_active: true,
        viewport: Some(Viewport {
            physical_size: UVec2::new(1600, 900),
            ..default()
        }),
        ..default()
    };
    let initial_focus = Vec3::new(1.0, 2.0, -3.0);
    let initial_distance = 12.0_f32;
    let mut rig = ArcballCamera {
        focus: initial_focus,
        yaw: 0.35,
        elevation: 0.25,
        distance: initial_distance,
        zoom_target: f64::from(initial_distance),
        ..default()
    };
    let mut transform = Transform::default();
    apply_rig(&rig, &mut transform);
    let initial_translation = transform.translation;
    let initial_rotation = transform.rotation;
    let mut projection = Projection::Perspective(PerspectiveProjection::default());
    let mut pan_orbit = default_pan_orbit_camera(rig.distance);
    let mut memory = CameraProjectionMemory::default();
    let config = CameraNavigationConfig::default();

    memory
        .switch(
            &camera,
            &mut rig,
            &mut transform,
            &mut projection,
            &mut pan_orbit,
            CameraProjectionMode::Perspective,
            CameraProjectionMode::Orthographic,
            &config,
        )
        .expect("perspective to orthographic switch must succeed");
    assert_eq!(
        projection_mode(&projection),
        Some(CameraProjectionMode::Orthographic),
        "camera should enter orthographic projection",
    );
    assert_eq!(rig.focus, initial_focus, "pivot must stay anchored");
    assert_eq!(
        transform.rotation, initial_rotation,
        "orientation must stay unchanged",
    );
    assert!(
        (rig.distance - initial_distance).abs() < 1.0e-3,
        "distance should be preserved entering orthographic mode",
    );

    memory
        .switch(
            &camera,
            &mut rig,
            &mut transform,
            &mut projection,
            &mut pan_orbit,
            CameraProjectionMode::Orthographic,
            CameraProjectionMode::Perspective,
            &config,
        )
        .expect("orthographic to perspective switch must succeed");
    assert_eq!(
        projection_mode(&projection),
        Some(CameraProjectionMode::Perspective),
        "camera should return to perspective projection",
    );
    assert_eq!(
        rig.focus, initial_focus,
        "pivot must stay anchored on return"
    );
    assert_eq!(
        transform.rotation, initial_rotation,
        "orientation must stay unchanged on return",
    );
    assert!(
        transform.translation.distance(initial_translation) < 5.0e-3,
        "roundtrip camera translation drifted from initial pose",
    );
    assert!(
        (rig.distance - initial_distance).abs() < 1.0e-3,
        "roundtrip distance drifted from initial pose",
    );

    let mut app = hierarchy_bridge_app();
    let first = app.world_mut().spawn(Visibility::Visible).id();
    let second = app.world_mut().spawn(Visibility::Visible).id();
    let first_anchor = SceneAnchor::active_session("/World/Window_A");
    let second_anchor = SceneAnchor::active_session("/World/Window_B");
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (first_anchor.clone(), first),
            (second_anchor.clone(), second),
        ]);

    let group_id = HierarchyNodeId::new("bim-group-windows");
    let first_id = HierarchyNodeId::new("bim-leaf-window-a");
    let second_id = HierarchyNodeId::new("bim-leaf-window-b");
    let read_model = HierarchyReadModel {
        source: HierarchySource::BimClassification,
        revision: 1,
        nodes: vec![
            HierarchyNodeReadModel::virtual_node_with_kind(
                group_id.clone(),
                None,
                "Windows".to_owned(),
                "Windows".to_owned(),
                HierarchyNodeKind::Group,
                false,
                true,
            ),
            HierarchyNodeReadModel::scene(
                first_id.clone(),
                Some(group_id.clone()),
                "Window A".to_owned(),
                "Windows / Window A".to_owned(),
                first_anchor.clone(),
                None,
                true,
                false,
            ),
            HierarchyNodeReadModel::scene(
                second_id.clone(),
                Some(group_id.clone()),
                "Window B".to_owned(),
                "Windows / Window B".to_owned(),
                second_anchor.clone(),
                None,
                true,
                false,
            ),
        ],
    };
    let visibility_index = HierarchyVisibilityIndex::from_targets(HashMap::from([
        (
            group_id.clone(),
            vec![
                HierarchyVisibilityTarget::PrimPath(first_anchor.prim_path.clone()),
                HierarchyVisibilityTarget::PrimPath(second_anchor.prim_path.clone()),
            ],
        ),
        (
            first_id,
            vec![HierarchyVisibilityTarget::PrimPath(first_anchor.prim_path)],
        ),
        (
            second_id,
            vec![HierarchyVisibilityTarget::PrimPath(second_anchor.prim_path)],
        ),
    ]));
    app.world_mut()
        .resource_mut::<ActiveHierarchyProvider>()
        .set(HierarchySource::BimClassification, None);
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() =
        CurrentHierarchyProjection::from_shared_parts_with_visibility(
            Arc::new(read_model.clone()),
            HierarchyPageIndex::from_read_model(&read_model),
            visibility_index,
        );

    let hide_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetHierarchyNodeVisibility {
            source: HierarchySource::BimClassification,
            node_id: group_id.clone(),
            visible: false,
        },
    );
    app.update();
    assert_eq!(
        app.world().get::<Visibility>(first).copied(),
        Some(Visibility::Hidden),
    );
    assert_eq!(
        app.world().get::<Visibility>(second).copied(),
        Some(Visibility::Hidden),
    );
    let hide_events = drain_events(&mut app);
    assert!(
        hide_events.iter().any(|envelope| {
            envelope.request_id.as_deref() == Some(hide_request.as_str())
                && matches!(
                    envelope.event,
                    ViewportEvent::HierarchyVisibilityChanged {
                        source: HierarchySource::BimClassification,
                        ref target,
                        visibility: HierarchyVisibilityState::Hidden,
                        ..
                    } if target == &group_id
                )
        }),
        "hide command must emit authoritative HierarchyVisibilityChanged(Hidden)",
    );

    let show_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetHierarchyNodeVisibility {
            source: HierarchySource::BimClassification,
            node_id: group_id.clone(),
            visible: true,
        },
    );
    app.update();
    assert_eq!(
        app.world().get::<Visibility>(first).copied(),
        Some(Visibility::Visible),
    );
    assert_eq!(
        app.world().get::<Visibility>(second).copied(),
        Some(Visibility::Visible),
    );
    let show_events = drain_events(&mut app);
    assert!(
        show_events.iter().any(|envelope| {
            envelope.request_id.as_deref() == Some(show_request.as_str())
                && matches!(
                    envelope.event,
                    ViewportEvent::HierarchyVisibilityChanged {
                        source: HierarchySource::BimClassification,
                        ref target,
                        visibility: HierarchyVisibilityState::Visible,
                        ..
                    } if target == &group_id
                )
        }),
        "show command must emit authoritative HierarchyVisibilityChanged(Visible)",
    );
}

#[test]
fn crop_section_selection_tint_and_uncrop_preserve_section_and_restore_originals() {
    let (mut app, entity, source) = clipping_fixture(true, 4.0);
    app.init_resource::<SelectedTargets>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SelectionColorOverrideState>();
    register_selection_projection_observers(&mut app);
    app.add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            sync_selection_color_overrides,
        )
            .chain()
            .before(sync_section_box_clipping),
    );

    let (selection, hover, uniform) = {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            materials.add(StandardMaterial::default()),
            materials.add(StandardMaterial::default()),
            materials.add(StandardMaterial::default()),
        )
    };
    app.insert_resource(SelectionColorMaterial(selection.clone()))
        .insert_resource(HoverColorMaterial(hover))
        .insert_resource(UniformRenderMaterial(uniform));

    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.selection.color_change_enabled = true;
        settings.0.selection.selection_color = ColorRgb8::new(0x10, 0x80, 0xF0);
    }

    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.5, 0.0, 0.0],
            half_extents: [0.5, 0.5, 0.5],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop pose");
    app.insert_resource(crop);

    let original_layers = RenderLayers::layer(3);
    app.world_mut()
        .entity_mut(entity)
        .insert(original_layers.clone());

    let anchor = SceneAnchor::active_session("/World/Qualified");
    app.insert_resource(SceneAnchorIndex::from_test_entity(anchor.clone(), entity));
    app.world_mut().resource_mut::<SectionBoxState>().targets = vec![anchor.clone()];
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(anchor.clone()),
            targets: vec![anchor],
        })
        .expect("valid selection");

    let inside_both = Vec3::new(0.5, 0.0, 0.0);
    let section_only = Vec3::new(-0.5, 0.0, 0.0);
    let outside_section = Vec3::new(2.25, 0.0, 0.0);

    for _ in 0..8 {
        app.update();
    }
    {
        let world = app.world();
        let clip_handle = &world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .expect("clipped and cropped entity must carry SectionClipMaterial")
            .0;
        let clip = world
            .resource::<Assets<SectionClipMaterial>>()
            .get(clip_handle)
            .expect("SectionClipMaterial asset must exist");
        assert!(clip.extension.keeps_world_point(inside_both));
        assert!(
            !clip.extension.keeps_world_point(section_only),
            "crop must clip points outside the crop volume",
        );
        assert!(
            !clip.extension.keeps_world_point(outside_section),
            "section must clip points outside the section volume",
        );
        assert!(world.get::<SelectionColorOverride>(entity).is_some());
        assert_eq!(world.get::<RenderLayers>(entity), Some(&original_layers));
        assert!(
            world
                .resource::<ViewportCrop>()
                .read_model()
                .surface_clipping_active
        );
    }

    app.world_mut().resource_mut::<ViewportCrop>().clear();
    for _ in 0..6 {
        app.update();
    }
    {
        let world = app.world();
        assert!(!world.resource::<ViewportCrop>().enabled());
        assert!(
            !world
                .resource::<ViewportCrop>()
                .read_model()
                .surface_clipping_active
        );
        let clip_handle = &world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .expect("section clipping must remain active after uncrop")
            .0;
        let clip = world
            .resource::<Assets<SectionClipMaterial>>()
            .get(clip_handle)
            .expect("SectionClipMaterial asset must remain resident");
        assert!(clip.extension.keeps_world_point(inside_both));
        assert!(
            clip.extension.keeps_world_point(section_only),
            "uncrop must restore section-only points",
        );
        assert!(
            !clip.extension.keeps_world_point(outside_section),
            "section must remain active after uncrop",
        );
        assert!(world.get::<SelectionColorOverride>(entity).is_some());
        assert_eq!(world.get::<RenderLayers>(entity), Some(&original_layers));
    }

    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = false;
        section.visible = false;
    }
    for _ in 0..8 {
        app.update();
    }
    {
        let world = app.world_mut();
        assert!(
            world
                .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
                .is_none(),
            "clearing section must remove SectionClipMaterial wrapper",
        );
        assert_eq!(
            world
                .query::<&MeshMaterial3d<SectionClipMaterial>>()
                .iter(world)
                .count(),
            0,
            "no SectionClipMaterial components should remain after clearing section",
        );
        assert!(world.get::<SelectionColorOverride>(entity).is_some());
        assert_eq!(
            world
                .resource::<SelectionColorOverrideState>()
                .accepted_tint_template(entity, world),
            Some(&selection),
            "unwrapped selected entity must report selection tint ownership",
        );
        assert_eq!(world.get::<RenderLayers>(entity), Some(&original_layers));
        assert!(
            world
                .resource::<SectionClipProjectionState>()
                .occlusion_compatible(),
            "occlusion compatibility should recover once section and crop are cleared",
        );
    }

    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .clear()
        .expect("clearing selection must succeed");
    for _ in 0..8 {
        app.update();
    }

    let world = app.world();
    assert!(
        world.get::<SelectionColorOverride>(entity).is_none(),
        "clearing selection must remove SelectionColorOverride",
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .expect("original standard material must be restored")
            .0,
        source,
    );
    assert_eq!(world.get::<RenderLayers>(entity), Some(&original_layers));
}

#[test]
fn transparent_inspection_wrapper_gates_cleanly_and_restores_opaque_material() {
    use bevy::pbr::MaterialExtension;

    const STAGE_GEN: u64 = 7;

    let mut inspection = InspectionTransparency::default();
    assert_eq!(inspection.opacity(STAGE_GEN, RenderMode::Shaded), None);
    assert!(inspection.set(0, Some(0.4)).is_err());
    assert!(inspection.set(STAGE_GEN, Some(0.35)).is_ok());
    assert_eq!(
        inspection.opacity(STAGE_GEN, RenderMode::Shaded),
        Some(0.35),
    );
    assert_eq!(
        inspection.opacity(STAGE_GEN, RenderMode::UniformColor),
        Some(0.35),
    );
    assert_eq!(inspection.opacity(STAGE_GEN + 1, RenderMode::Shaded), None);
    assert_eq!(
        inspection.opacity(STAGE_GEN, RenderMode::RayTraced),
        None,
        "RayTraced mode must not advertise inspection transparency",
    );
    assert!(
        inspection.set(STAGE_GEN, Some(f32::NAN)).is_err(),
        "NaN opacity must be rejected",
    );
    assert_eq!(
        inspection.opacity(STAGE_GEN, RenderMode::Shaded),
        Some(0.35),
        "rejected opacity must preserve previous state",
    );

    let transmissive = StandardMaterial {
        alpha_mode: AlphaMode::Blend,
        specular_transmission: 0.5,
        ..default()
    };
    assert!(
        !inspection_material_supported(&transmissive),
        "transmissive surfaces must be rejected by inspection admission",
    );
    assert!(inspection_material_supported(&StandardMaterial::default()));

    let (mut app, entity, source) = clipping_fixture(false, 4.0);
    app.insert_resource(StageInfo {
        activation_generation: STAGE_GEN,
        ..default()
    });
    app.insert_resource(inspection);
    app.init_resource::<SelectedTargets>();
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;

    let anchor = SceneAnchor::active_session("/World/Qualified");
    app.insert_resource(SceneAnchorIndex::from_test_entity(anchor.clone(), entity));
    app.world_mut().resource_mut::<SectionBoxState>().targets = vec![anchor.clone()];
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(anchor.clone()),
            targets: vec![anchor],
        })
        .expect("valid selection");

    for _ in 0..6 {
        app.update();
    }
    {
        let world = app.world();
        let clip_handle = &world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .expect("inspection surface should use SectionClipMaterial")
            .0;
        let clip = world
            .resource::<Assets<SectionClipMaterial>>()
            .get(clip_handle)
            .expect("inspection material asset must exist");
        assert_eq!(
            clip.extension.alpha_mode_override(),
            Some(AlphaMode::Blend),
            "inspection surfaces must use alpha blending",
        );
        assert!(
            !world
                .resource::<SectionClipProjectionState>()
                .occlusion_compatible(),
            "active inspection wrapper must block occlusion compatibility",
        );
    }

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::RayTraced;
    for _ in 0..6 {
        app.update();
    }
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none(),
        "unsupported RayTraced mode must withdraw the inspection wrapper",
    );

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.world_mut()
        .resource_mut::<InspectionTransparency>()
        .set(STAGE_GEN, None)
        .expect("clearing inspection must succeed");
    for _ in 0..6 {
        app.update();
    }
    let restored = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .expect("original standard material must remain bound")
        .0
        .clone();
    assert_eq!(restored, source);
    assert_eq!(
        app.world()
            .resource::<Assets<StandardMaterial>>()
            .get(&restored)
            .expect("restored material asset must exist")
            .alpha_mode,
        AlphaMode::Opaque,
    );
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .occlusion_compatible(),
    );
}

#[test]
fn lighting_admission_and_occlusion_policy_fallback_stay_gated_under_section() {
    use bevy::pbr::CameraRelativeLighting;
    use bevy::pbr::wireframe::WireframeConfig;
    use bevy_glacial::prelude::{GizmoOptions, GroundGrid};

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        bevy::transform::TransformPlugin,
        bevy::gizmos::GizmoPlugin,
        OverlaysPlugin,
    ))
    .init_asset::<Mesh>()
    .init_asset::<bevy::mesh::skinning::SkinnedMeshInverseBindposes>()
    .init_asset::<StandardMaterial>()
    .init_asset::<SectionClipMaterial>()
    .init_resource::<crate::viewport::navigation::input::ViewportNavigationInput>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<CameraMount>()
    .init_resource::<StageInfo>()
    .init_resource::<SceneAnchorIndex>()
    .init_resource::<SelectedTargets>()
    .init_resource::<ViewportEventOutbox>()
    .init_resource::<ClearColor>()
    .init_resource::<usd_bevy::FallbackMaterialColor>()
    .init_resource::<GizmoOptions>()
    .init_resource::<GroundGrid>()
    .init_resource::<WireframeConfig>();

    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;

    let authored_color = Color::srgb(0.9, 0.8, 0.7);
    let authored_illuminance = 1_234.0;
    let authored_light = app
        .world_mut()
        .spawn(DirectionalLight {
            color: authored_color,
            illuminance: authored_illuminance,
            shadow_maps_enabled: true,
            ..default()
        })
        .id();

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[-2.5, 0.0, 0.0], [2.5, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    let mesh_handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let source_material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let mesh_entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh_handle),
            Transform::IDENTITY,
            bevy::camera::primitives::Aabb::from_min_max(
                Vec3::new(-2.5, 0.0, -1.0),
                Vec3::new(2.5, 1.0, 1.0),
            ),
            MeshMaterial3d(source_material.clone()),
            ProjectedSourceMaterial(source_material),
            UsdPrimRef {
                path: "/World/Qualified".to_owned(),
            },
        ))
        .id();
    let anchor = SceneAnchor::active_session("/World/Qualified");
    app.insert_resource(SceneAnchorIndex::from_test_entity(
        anchor.clone(),
        mesh_entity,
    ));

    let camera = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            Camera {
                is_active: true,
                viewport: Some(Viewport {
                    physical_size: UVec2::new(1280, 720),
                    ..default()
                }),
                ..default()
            },
            Transform::IDENTITY,
            Projection::Perspective(PerspectiveProjection::default()),
            ArcballCamera::default(),
            Msaa::Off,
            DepthPrepass,
        ))
        .id();

    let assert_authored_light_preserved = |world: &World| {
        let light = world
            .get::<DirectionalLight>(authored_light)
            .expect("authored directional light must remain intact");
        assert_eq!(light.illuminance, authored_illuminance);
        assert_eq!(light.color, authored_color);
        assert!(light.shadow_maps_enabled);
    };

    // Positive admission: free Arcball camera + Shaded mode + camera_relative_lighting = true.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .environment
        .camera_relative_lighting = true;
    app.update();

    let first_key = {
        let world = app.world();
        assert!(
            world
                .resource::<ViewerSettingsState>()
                .0
                .camera_relative_lighting_admitted,
            "free Arcball camera in Shaded mode must admit camera-relative lighting",
        );
        let policy = world.resource::<CameraRelativeLighting>();
        assert_eq!(policy.camera, Some(camera));
        let key = policy
            .key_light
            .expect("admitted lighting policy must spawn an owned key light");
        let key_light = world
            .get::<DirectionalLight>(key)
            .expect("owned key light entity must carry DirectionalLight");
        assert_eq!(key_light.color, Color::WHITE);
        assert_eq!(key_light.illuminance, 5_000.0);
        assert_authored_light_preserved(world);
        assert!(world.get::<OcclusionCulling>(camera).is_none());
        assert!(world.get::<DepthPrepass>(camera).is_some());
        key
    };
    let admitted_events = drain_events(&mut app);
    assert!(
        admitted_events.iter().any(|envelope| {
            matches!(
                &envelope.event,
                ViewportEvent::ViewerSettingsChanged { settings }
                    if settings.camera_relative_lighting_admitted
            )
        }),
        "admitting camera-relative lighting must publish ViewerSettingsChanged",
    );

    // Negative admission: mounted camera retains ArcballCamera component but must deny lighting.
    *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Mounted {
        prim_path: "/World/AuthoredCamera".to_owned(),
    };
    app.update();
    {
        let world = app.world();
        assert!(
            !world
                .resource::<ViewerSettingsState>()
                .0
                .camera_relative_lighting_admitted,
            "mounted camera must deny camera-relative lighting",
        );
        assert!(world.resource::<CameraRelativeLighting>().camera.is_none());
        assert!(
            world.get_entity(first_key).is_err(),
            "denying lighting must despawn the owned key light",
        );
        assert_authored_light_preserved(world);
    }

    // Re-admit with free Arcball camera, then deny via unsupported Wireframe render mode.
    *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Arcball;
    app.update();
    let second_key = app
        .world()
        .resource::<CameraRelativeLighting>()
        .key_light
        .expect("re-admitted lighting policy must spawn a fresh key light");
    assert_eq!(
        app.world().resource::<CameraRelativeLighting>().camera,
        Some(camera),
    );
    assert!(app.world().get_entity(second_key).is_ok());

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Wireframe;
    app.update();
    {
        let world = app.world();
        assert!(
            !world
                .resource::<ViewerSettingsState>()
                .0
                .camera_relative_lighting_admitted,
            "Wireframe render mode must deny camera-relative lighting",
        );
        assert!(world.resource::<CameraRelativeLighting>().camera.is_none());
        assert!(
            world.get_entity(second_key).is_err(),
            "Wireframe mode must despawn the owned key light",
        );
        assert_authored_light_preserved(world);
    }

    // Re-admit in Shaded mode, then explicitly disable camera_relative_lighting to verify cleanup.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();
    let third_key = app
        .world()
        .resource::<CameraRelativeLighting>()
        .key_light
        .expect("Shaded mode must re-admit camera-relative lighting");
    assert_eq!(
        app.world().resource::<CameraRelativeLighting>().camera,
        Some(camera),
    );

    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .environment
        .camera_relative_lighting = false;
    app.update();
    {
        let world = app.world();
        assert!(
            !world
                .resource::<ViewerSettingsState>()
                .0
                .camera_relative_lighting_admitted,
            "disabling camera_relative_lighting must clear admission",
        );
        assert!(world.resource::<CameraRelativeLighting>().camera.is_none());
        assert!(
            world.get_entity(third_key).is_err(),
            "disabling camera_relative_lighting must despawn the owned key light",
        );
        assert_authored_light_preserved(world);
    }

    // Active section box and clipping fallback under real QualifiedOcclusionPlugin.
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(anchor.clone()),
            targets: vec![anchor],
        })
        .expect("valid selection");
    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.environment.camera_relative_lighting = true;
        settings.set_section_box_enabled(true);
    }
    for _ in 0..3 {
        app.update();
    }
    {
        let world = app.world();
        assert!(
            world
                .resource::<ViewerSettingsState>()
                .0
                .camera_relative_lighting_admitted,
            "camera-relative lighting remains admitted when section box is enabled",
        );
        assert!(
            world
                .resource::<ViewerSettingsState>()
                .section_box_enabled(),
        );
        assert!(
            world.resource::<SectionBoxState>().enabled,
            "sync_section_box_state must enable the section box for the selected target",
        );
        assert!(
            !world
                .resource::<SectionClipProjectionState>()
                .occlusion_compatible(),
            "active section clipping must mark occlusion incompatible",
        );
        assert!(
            world.get::<OcclusionCulling>(camera).is_none(),
            "auto occlusion must stay gated off under active section clipping",
        );
        assert!(
            world.get::<DepthPrepass>(camera).is_some(),
            "unowned DepthPrepass must survive occlusion fallback",
        );
    }

    // Clear section box and confirm occlusion compatibility recovers while unowned DepthPrepass stays.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .set_section_box_enabled(false);
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .clear()
        .expect("clearing selection must succeed");
    for _ in 0..3 {
        app.update();
    }
    {
        let world = app.world();
        assert!(
            world
                .resource::<SectionClipProjectionState>()
                .occlusion_compatible(),
            "clearing section box must restore occlusion compatibility",
        );
        assert!(world.get::<OcclusionCulling>(camera).is_none());
        assert!(
            world.get::<DepthPrepass>(camera).is_some(),
            "unowned DepthPrepass must remain intact after section fallback clears",
        );
    }
}

#[test]
fn qualified_occlusion_plugin_updates_without_resource_query_conflict() {
    use crate::viewport::rendering::occlusion::QualifiedOcclusionPlugin;

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        QualifiedOcclusionPlugin,
    ))
    .init_resource::<ViewerSettingsState>()
    .init_resource::<DisplayToggles>()
    .init_resource::<SectionClipProjectionState>()
    .init_resource::<CameraMount>();

    let camera = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            Camera {
                is_active: true,
                viewport: Some(Viewport {
                    physical_size: UVec2::new(1280, 720),
                    ..default()
                }),
                ..default()
            },
            Projection::Perspective(PerspectiveProjection::default()),
            ArcballCamera::default(),
            Msaa::Off,
            DepthPrepass,
        ))
        .id();

    app.update();
    app.update();

    assert!(
        app.world().get::<OcclusionCulling>(camera).is_none(),
        "unqualified headless environment must keep OcclusionCulling disabled",
    );
    assert!(
        app.world().get::<DepthPrepass>(camera).is_some(),
        "unowned DepthPrepass must remain intact after QualifiedOcclusionPlugin update",
    );
}
