use super::super::render::{ScissorRect, compute_scissor_rect, depth_range_qualified};
use super::*;
use crate::api::ViewerSettingsState;
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::section_box::SectionBoxState;
use crate::viewport::navigation::section_box::clipping::{
    SectionClipDiagnostics, register_surface_observers, sync_section_box_clipping,
};
use crate::viewport::navigation::section_box::crop::ViewportCrop;
use crate::viewport::navigation::selection::{
    HoverColorMaterial, HoverPickStats, HoveredTarget, PointClick, update_hover_target,
};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use bevy::asset::{AssetPlugin, RenderAssetUsages};
use bevy::camera::{CameraProjection, RenderTarget};
use bevy::mesh::PrimitiveTopology;
use bevy::mesh::skinning::{SkinnedMesh, SkinnedMeshInverseBindposes};
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use viewport_protocol::SceneAnchor;
use viewport_protocol::viewport::interaction::CropBoxPose;

fn cube_triangles(half: f32) -> Vec<[f32; 3]> {
    let p = [
        [-half, -half, -half],
        [half, -half, -half],
        [half, half, -half],
        [-half, half, -half],
        [-half, -half, half],
        [half, -half, half],
        [half, half, half],
        [-half, half, half],
    ];
    let idx: [usize; 36] = [
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 1, 2, 6, 1, 6, 5, 2, 3, 7, 2, 7, 6,
        3, 0, 4, 3, 4, 7,
    ];
    idx.into_iter().map(|i| p[i]).collect()
}

fn mesh_from_triangles(positions: Vec<[f32; 3]>) -> Mesh {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh
}

fn cube_mesh(half: f32) -> Mesh {
    mesh_from_triangles(cube_triangles(half))
}

fn open_cube_mesh(half: f32) -> Mesh {
    let mut tris = cube_triangles(half);
    tris.truncate(30);
    mesh_from_triangles(tris)
}

fn setup_cap_app(msaa: Msaa, crop_pose: CropBoxPose) -> App {
    let mut app = App::new();
    let mut crop = ViewportCrop::default();
    crop.restore(1, crop_pose).expect("valid crop");
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .init_asset::<Image>()
        .init_asset::<SkinnedMeshInverseBindposes>()
        .insert_resource(CapCandidates::default())
        .insert_resource(CapRuntimeStatus::default())
        .insert_resource(SectionBoxState::default())
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .insert_resource(crop)
        .add_systems(Update, (sync_section_box_clipping, collect_caps).chain());
    register_surface_observers(&mut app);

    app.world_mut().spawn((
        Camera3d::default(),
        Camera::default(),
        msaa,
        Projection::Perspective(PerspectiveProjection::default()),
        GlobalTransform::from(Transform::from_xyz(0.0, 0.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y)),
    ));
    app
}

fn default_z_crop() -> CropBoxPose {
    CropBoxPose {
        center: [0.0, 0.0, -0.5],
        half_extents: [2.0, 2.0, 0.5],
        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
    }
}

fn spawn_solid(
    app: &mut App,
    prim_path: &str,
    mesh: Handle<Mesh>,
    material: Handle<StandardMaterial>,
) -> Entity {
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(material.clone()),
            ProjectedSourceMaterial(material),
            UsdPrimRef {
                path: prim_path.to_owned(),
            },
        ))
        .id();
    app.insert_resource(SceneAnchorIndex::from_test_entity(
        SceneAnchor::active_session(prim_path),
        entity,
    ));
    entity
}

#[test]
fn default_policy_admits_msaa_sample4_off_uniform_color_and_rejects_unsupported_modes() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.4, 0.6, 0.8)));
    let uniform_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.75, 0.75, 0.75)));
    app.insert_resource(UniformRenderMaterial(uniform_mat));
    spawn_solid(&mut app, "/World/Solid", mesh, material);

    for _ in 0..4 {
        app.update();
    }
    assert!(app.world().resource::<CapRuntimeStatus>().supported);
    assert_eq!(app.world().resource::<CapCandidates>().occurrences.len(), 1);
    assert_eq!(
        app.world()
            .resource::<CapRuntimeStatus>()
            .uncapped_surface_count,
        0
    );

    // Switch to Msaa::Off: still supported and capped.
    let cam = app
        .world_mut()
        .query_filtered::<Entity, With<Camera3d>>()
        .single(app.world())
        .expect("camera");
    app.world_mut().entity_mut(cam).insert(Msaa::Off);
    app.update();
    assert!(app.world().resource::<CapRuntimeStatus>().supported);
    assert_eq!(app.world().resource::<CapCandidates>().occurrences.len(), 1);

    // Switch to RenderMode::UniformColor: still supported.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();
    assert!(app.world().resource::<CapRuntimeStatus>().supported);
    assert_eq!(app.world().resource::<CapCandidates>().occurrences.len(), 1);

    // Switch to RenderMode::Wireframe: unsupported.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Wireframe;
    app.update();
    assert!(!app.world().resource::<CapRuntimeStatus>().supported);
    assert!(
        app.world()
            .resource::<CapCandidates>()
            .occurrences
            .is_empty()
    );

    // Restore Shaded, add DeferredPrepass: unsupported.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.world_mut().entity_mut(cam).insert(DeferredPrepass);
    app.update();
    assert!(!app.world().resource::<CapRuntimeStatus>().supported);
    assert!(
        app.world()
            .resource::<CapCandidates>()
            .occurrences
            .is_empty()
    );

    // Remove DeferredPrepass, set Msaa::Sample8: unsupported.
    app.world_mut()
        .entity_mut(cam)
        .remove::<DeferredPrepass>()
        .insert(Msaa::Sample8);
    app.update();
    assert!(!app.world().resource::<CapRuntimeStatus>().supported);
    assert!(
        app.world()
            .resource::<CapCandidates>()
            .occurrences
            .is_empty()
    );
}

#[test]
fn prototype_instanced_occurrence_is_admitted_for_section_caps() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.2, 0.7, 0.3)));
    let parent = app
        .world_mut()
        .spawn((
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            UsdPrimRef {
                path: "/World/InstanceA".to_owned(),
            },
        ))
        .id();
    let proto_part = app
        .world_mut()
        .spawn((
            ChildOf(parent),
            Mesh3d(mesh),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(material.clone()),
            ProjectedSourceMaterial(material),
            UsdPrototypePart(Arc::from("/World/Proto")),
        ))
        .id();
    app.insert_resource(SceneAnchorIndex::from_test_entity(
        SceneAnchor::active_session("/World/InstanceA"),
        parent,
    ));

    for _ in 0..4 {
        app.update();
    }
    let candidates = app.world().resource::<CapCandidates>();
    assert_eq!(candidates.occurrences.len(), 1);
    assert_eq!(candidates.occurrences[0].pick_entity, proto_part);
    assert_eq!(
        app.world()
            .resource::<CapRuntimeStatus>()
            .uncapped_surface_count,
        0
    );
}

#[test]
fn multi_material_subset_group_combines_siblings_picks_dominant_material_and_keeps_tint() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let all_tris = cube_triangles(1.0);
    // Split 12 triangles into an 8-triangle (4 faces, dominant area) subset and a 4-triangle subset.
    let major_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(mesh_from_triangles(all_tris[..24].to_vec()));
    let minor_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(mesh_from_triangles(all_tris[24..].to_vec()));

    let major_color = Color::srgb(0.1, 0.3, 0.9);
    let minor_color = Color::srgb(0.9, 0.1, 0.1);
    let major_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(major_color));
    let minor_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(minor_color));

    let parent = app
        .world_mut()
        .spawn((
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            UsdPrimRef {
                path: "/World/WallMultiMat".to_owned(),
            },
        ))
        .id();
    let _major_child = app
        .world_mut()
        .spawn((
            ChildOf(parent),
            Mesh3d(major_mesh),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(major_mat.clone()),
            ProjectedSourceMaterial(major_mat),
            UsdMeshSubsetPart {
                mesh_path: Arc::from("/World/WallMultiMat"),
                subset_path: Some(Arc::from("/World/WallMultiMat/major")),
                face_indices: Arc::from([0, 1, 2, 3, 4, 5, 6, 7]),
            },
        ))
        .id();
    let _minor_child = app
        .world_mut()
        .spawn((
            ChildOf(parent),
            Mesh3d(minor_mesh),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(minor_mat.clone()),
            ProjectedSourceMaterial(minor_mat),
            UsdMeshSubsetPart {
                mesh_path: Arc::from("/World/WallMultiMat"),
                subset_path: Some(Arc::from("/World/WallMultiMat/minor")),
                face_indices: Arc::from([8, 9, 10, 11]),
            },
        ))
        .id();
    app.insert_resource(SceneAnchorIndex::from_test_entity(
        SceneAnchor::active_session("/World/WallMultiMat"),
        parent,
    ));

    for _ in 0..4 {
        app.update();
    }
    let candidates = app.world().resource::<CapCandidates>();
    assert_eq!(candidates.occurrences.len(), 1);
    assert_eq!(candidates.occurrences[0].pick_entity, parent);
    let expected = major_color.to_linear();
    let got = candidates.occurrences[0].material.base_color;
    assert!((got.x - expected.red).abs() < 1.0e-4);
    assert!((got.y - expected.green).abs() < 1.0e-4);
    assert!((got.z - expected.blue).abs() < 1.0e-4);

    // Activate genuine hover tint through sync_section_box_clipping and confirm cap adopts it.
    let hover_color = Color::srgb(0.95, 0.45, 0.1);
    let hover_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(hover_color));
    app.insert_resource(HoverColorMaterial(hover_mat));
    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.selection.hover_color_change_enabled = true;
    }
    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(SceneAnchor::active_session("/World/WallMultiMat"));
    for _ in 0..4 {
        app.update();
    }
    let tinted = app.world().resource::<CapCandidates>().occurrences[0]
        .material
        .base_color;
    let expected_tint = hover_color.to_linear();
    assert!((tinted.x - expected_tint.red).abs() < 1.0e-3);
    assert!((tinted.y - expected_tint.green).abs() < 1.0e-3);
    assert!((tinted.z - expected_tint.blue).abs() < 1.0e-3);
}

#[test]
fn non_solid_transparent_skinned_morphed_and_lod_surfaces_increment_uncapped_count() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let solid_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let open_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(open_cube_mesh(1.0));
    let opaque_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.5, 0.5, 0.5)));
    let blend_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgba(0.5, 0.5, 0.5, 0.5),
            alpha_mode: AlphaMode::Blend,
            ..default()
        });
    let transmissive_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::WHITE,
            specular_transmission: 0.7,
            ..default()
        });
    let bindposes = app
        .world_mut()
        .resource_mut::<Assets<SkinnedMeshInverseBindposes>>()
        .add(SkinnedMeshInverseBindposes::from(vec![Mat4::IDENTITY]));
    let joint = app.world_mut().spawn_empty().id();

    let mut entries = Vec::new();
    let specs: Vec<(&str, Handle<Mesh>, Handle<StandardMaterial>, u8)> = vec![
        ("/World/Open", open_mesh, opaque_mat.clone(), 0),
        ("/World/Blend", solid_mesh.clone(), blend_mat, 0),
        ("/World/Glass", solid_mesh.clone(), transmissive_mat, 0),
        ("/World/Skinned", solid_mesh.clone(), opaque_mat.clone(), 1),
        ("/World/Lod", solid_mesh.clone(), opaque_mat.clone(), 2),
        ("/World/Solid", solid_mesh.clone(), opaque_mat, 0),
    ];
    for (path, mesh, mat, kind) in specs {
        let mut entity_cmd = app.world_mut().spawn((
            Mesh3d(mesh.clone()),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(mat.clone()),
            ProjectedSourceMaterial(mat),
            UsdPrimRef {
                path: path.to_owned(),
            },
        ));
        if kind == 1 {
            entity_cmd.insert(SkinnedMesh {
                inverse_bindposes: bindposes.clone(),
                joints: vec![joint],
            });
        } else if kind == 2 {
            entity_cmd.insert(GeneratedLodSource(mesh));
        }
        let entity = entity_cmd.id();
        entries.push((SceneAnchor::active_session(path), entity));
    }
    app.insert_resource(SceneAnchorIndex::from_test_entities(entries));

    for _ in 0..4 {
        app.update();
    }
    let status = *app.world().resource::<CapRuntimeStatus>();
    let candidates = app.world().resource::<CapCandidates>();
    assert!(status.supported);
    assert_eq!(candidates.occurrences.len(), 1);
    assert_eq!(status.capped_occurrence_count, 1);
    assert_eq!(status.uncapped_surface_count, 5);
}

#[test]
fn base_color_texture_albedo_multiplies_cap_base_color() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    // Solid warm-terracotta sRGB 2x2 texture.
    let pixels = vec![204u8, 102, 51, 255].repeat(4);
    let image = Image::new(
        Extent3d {
            width: 2,
            height: 2,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        pixels,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::MAIN_WORLD,
    );
    let image_handle = app.world_mut().resource_mut::<Assets<Image>>().add(image);
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::WHITE,
            base_color_texture: Some(image_handle),
            ..default()
        });
    spawn_solid(&mut app, "/World/TexturedBrick", mesh, material);

    for _ in 0..4 {
        app.update();
    }
    let base = app.world().resource::<CapCandidates>().occurrences[0]
        .material
        .base_color;
    let expected = Color::srgb_u8(204, 102, 51).to_linear();
    assert!((base.x - expected.red).abs() < 1.0e-3, "r={}", base.x);
    assert!((base.y - expected.green).abs() < 1.0e-3, "g={}", base.y);
    assert!((base.z - expected.blue).abs() < 1.0e-3, "b={}", base.z);
}

#[test]
fn vertex_color_albedo_multiplies_cap_base_color_and_yields_to_tint_and_uniform_mode() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let mut colored_cube = cube_mesh(1.0);
    let vertex_count = colored_cube.count_vertices();
    colored_cube.insert_attribute(
        Mesh::ATTRIBUTE_COLOR,
        vec![[0.5_f32, 0.65, 0.85, 1.0]; vertex_count],
    );
    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(colored_cube);
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::WHITE,
            ..default()
        });
    let hover_color = Color::srgb(0.9, 0.55, 0.1);
    let hover_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(hover_color));
    let uniform_color = Color::srgb(0.72, 0.72, 0.72);
    let uniform_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(uniform_color));
    app.insert_resource(HoverColorMaterial(hover_mat));
    app.insert_resource(UniformRenderMaterial(uniform_mat));
    spawn_solid(&mut app, "/World/VertexColoredSolid", mesh, material);

    // Shaded mode without tint multiplies linear Mesh::ATTRIBUTE_COLOR into cap base_color.
    for _ in 0..4 {
        app.update();
    }
    let shaded_base = app.world().resource::<CapCandidates>().occurrences[0]
        .material
        .base_color;
    assert!((shaded_base.x - 0.5).abs() < 1.0e-4, "r={}", shaded_base.x);
    assert!((shaded_base.y - 0.65).abs() < 1.0e-4, "g={}", shaded_base.y);
    assert!((shaded_base.z - 0.85).abs() < 1.0e-4, "b={}", shaded_base.z);

    // Active hover/selection tint overrides vertex-color multiplication.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .hover_color_change_enabled = true;
    app.world_mut().resource_mut::<HoveredTarget>().anchor =
        Some(SceneAnchor::active_session("/World/VertexColoredSolid"));
    for _ in 0..4 {
        app.update();
    }
    let tinted_base = app.world().resource::<CapCandidates>().occurrences[0]
        .material
        .base_color;
    let expected_tint = hover_color.to_linear();
    assert!(
        (tinted_base.x - expected_tint.red).abs() < 1.0e-3
            && (tinted_base.y - expected_tint.green).abs() < 1.0e-3
            && (tinted_base.z - expected_tint.blue).abs() < 1.0e-3,
        "hover tint must override vertex color: got={tinted_base:?}, expected={expected_tint:?}"
    );

    // UniformColor mode without tint uses uniform material albedo without vertex-color multiplication.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .hover_color_change_enabled = false;
    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    for _ in 0..4 {
        app.update();
    }
    let uniform_base = app.world().resource::<CapCandidates>().occurrences[0]
        .material
        .base_color;
    let expected_uniform = uniform_color.to_linear();
    assert!(
        (uniform_base.x - expected_uniform.red).abs() < 1.0e-3
            && (uniform_base.y - expected_uniform.green).abs() < 1.0e-3
            && (uniform_base.z - expected_uniform.blue).abs() < 1.0e-3,
        "UniformColor mode must not multiply authored vertex color: got={uniform_base:?}, expected={expected_uniform:?}"
    );
}

#[test]
fn subset_group_uses_dominant_sibling_vertex_color_for_cap_albedo() {
    let mut app = setup_cap_app(Msaa::Sample4, default_z_crop());
    let all_tris = cube_triangles(1.0);
    // 10 triangles (5 faces) vs 2 triangles (1 face): dominant sibling carries warm amber vertex color.
    let mut dominant_mesh_asset = mesh_from_triangles(all_tris[..30].to_vec());
    let dom_verts = dominant_mesh_asset.count_vertices();
    dominant_mesh_asset.insert_attribute(
        Mesh::ATTRIBUTE_COLOR,
        vec![[0.8_f32, 0.4, 0.2, 1.0]; dom_verts],
    );
    let mut minor_mesh_asset = mesh_from_triangles(all_tris[30..].to_vec());
    let minor_verts = minor_mesh_asset.count_vertices();
    minor_mesh_asset.insert_attribute(
        Mesh::ATTRIBUTE_COLOR,
        vec![[0.1_f32, 0.9, 0.9, 1.0]; minor_verts],
    );

    let dominant_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(dominant_mesh_asset);
    let minor_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(minor_mesh_asset);
    let white_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::WHITE));

    let parent = app
        .world_mut()
        .spawn((
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            UsdPrimRef {
                path: "/World/VertexColoredSubsetSolid".to_owned(),
            },
        ))
        .id();
    app.world_mut().spawn((
        ChildOf(parent),
        Mesh3d(dominant_mesh),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        MeshMaterial3d(white_mat.clone()),
        ProjectedSourceMaterial(white_mat.clone()),
        UsdMeshSubsetPart {
            mesh_path: Arc::from("/World/VertexColoredSubsetSolid"),
            subset_path: Some(Arc::from("/World/VertexColoredSubsetSolid/dominant")),
            face_indices: Arc::from([0, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
        },
    ));
    app.world_mut().spawn((
        ChildOf(parent),
        Mesh3d(minor_mesh),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        MeshMaterial3d(white_mat.clone()),
        ProjectedSourceMaterial(white_mat),
        UsdMeshSubsetPart {
            mesh_path: Arc::from("/World/VertexColoredSubsetSolid"),
            subset_path: Some(Arc::from("/World/VertexColoredSubsetSolid/minor")),
            face_indices: Arc::from([10, 11]),
        },
    ));
    app.insert_resource(SceneAnchorIndex::from_test_entity(
        SceneAnchor::active_session("/World/VertexColoredSubsetSolid"),
        parent,
    ));

    for _ in 0..4 {
        app.update();
    }
    let candidates = app.world().resource::<CapCandidates>();
    assert_eq!(candidates.occurrences.len(), 1);
    let base = candidates.occurrences[0].material.base_color;
    assert!((base.x - 0.8).abs() < 1.0e-4, "r={}", base.x);
    assert!((base.y - 0.4).abs() < 1.0e-4, "g={}", base.y);
    assert!((base.z - 0.2).abs() < 1.0e-4, "b={}", base.z);
}

#[test]
fn close_zoom_depth_range_qualification_and_orthographic_far_guard() {
    let geometry = Arc::new(qualify_triangles(cube_triangles(1.0)).expect("cube"));
    let occurrence = Occurrence {
        entity: Entity::from_bits(1),
        pick_entity: Entity::from_bits(1),
        geometry_id: 1,
        geometry,
        world_from_local: Mat4::IDENTITY,
        planes: vec![Vec4::new(0.0, 0.0, -1.0, 0.0)],
        cap_planes: vec![Vec4::new(0.0, 0.0, -1.0, 0.0)],
        material: CapMaterialProps {
            base_color: Vec4::ONE,
            emissive: Vec4::ZERO,
            reflectance: Vec3::splat(0.5),
            perceptual_roughness: 0.5,
            metallic: 0.0,
            flags: 0,
        },
    };

    // Camera placed strictly INSIDE the mesh world AABB so front corners cross the near plane.
    let perspective = PerspectiveProjection {
        fov: std::f32::consts::FRAC_PI_3,
        aspect_ratio: 16.0 / 9.0,
        near: 0.1,
        ..default()
    }
    .get_clip_from_view();
    let view_from_world = Transform::from_xyz(0.0, 0.0, 0.4)
        .looking_at(Vec3::new(0.0, 0.0, -1.0), Vec3::Y)
        .to_matrix()
        .inverse();
    let clip_from_world = perspective * view_from_world;
    assert!(
        depth_range_qualified(&occurrence, clip_from_world, false, false),
        "close-zoom perspective near-plane crossing must remain qualified"
    );

    // Orthographic camera whose finite far plane slices behind z = -0.5.
    let ortho = OrthographicProjection {
        near: 0.0,
        far: 1.0,
        ..OrthographicProjection::default_3d()
    }
    .get_clip_from_view();
    // Reverse-Z orthographic: near = 0.0 -> clip.z = 1.0, far = 1.0 -> clip.z = 0.0.
    // Place camera at z = 0.5 looking along -Z so corner at z = -1.0 is at view_z = -1.5 (past far = 1.0).
    let ortho_view = Transform::from_xyz(0.0, 0.0, 0.5)
        .looking_at(Vec3::new(0.0, 0.0, -1.0), Vec3::Y)
        .to_matrix()
        .inverse();
    let ortho_clip = ortho * ortho_view;
    assert!(
        !depth_range_qualified(&occurrence, ortho_clip, true, false),
        "orthographic far-clipped solid must be guarded without hardware depth clamp"
    );
    assert!(
        depth_range_qualified(&occurrence, ortho_clip, true, true),
        "orthographic far-clipped solid qualifies when unclipped_depth is supported"
    );
}

#[test]
fn scissor_rect_clamps_to_viewport_and_falls_back_across_near_plane() {
    let geometry = Arc::new(qualify_triangles(cube_triangles(0.5)).expect("cube"));
    let occurrence = Occurrence {
        entity: Entity::from_bits(1),
        pick_entity: Entity::from_bits(1),
        geometry_id: 1,
        geometry,
        world_from_local: Mat4::IDENTITY,
        planes: vec![],
        cap_planes: vec![],
        material: CapMaterialProps {
            base_color: Vec4::ONE,
            emissive: Vec4::ZERO,
            reflectance: Vec3::splat(0.5),
            perceptual_roughness: 0.5,
            metallic: 0.0,
            flags: 0,
        },
    };
    let perspective = PerspectiveProjection {
        fov: std::f32::consts::FRAC_PI_3,
        aspect_ratio: 1.0,
        near: 0.1,
        ..default()
    }
    .get_clip_from_view();
    let origin = UVec2::new(10, 20);
    let extent = UVec2::new(400, 400);

    // Distant cube: tight scissor strictly inside viewport.
    let far_view = Transform::from_xyz(0.0, 0.0, 6.0)
        .looking_at(Vec3::ZERO, Vec3::Y)
        .to_matrix()
        .inverse();
    let tight = compute_scissor_rect(&occurrence, perspective * far_view, origin, extent)
        .expect("visible cube should produce tight scissor");
    assert!(tight.x >= origin.x && tight.y >= origin.y);
    assert!(tight.x + tight.width <= origin.x + extent.x);
    assert!(tight.y + tight.height <= origin.y + extent.y);
    assert!(tight.width < extent.x && tight.height < extent.y);

    // Camera inside cube AABB (crosses near plane): falls back to full active viewport.
    let close_view = Transform::from_xyz(0.0, 0.0, 0.2)
        .looking_at(Vec3::NEG_Z, Vec3::Y)
        .to_matrix()
        .inverse();
    let fallback = compute_scissor_rect(&occurrence, perspective * close_view, origin, extent)
        .expect("near-plane crossing should fall back to full viewport");
    assert_eq!(
        fallback,
        ScissorRect {
            x: origin.x,
            y: origin.y,
            width: extent.x,
            height: extent.y,
        }
    );

    // Cube shifted off-screen to the right: culled (`None`).
    let mut offscreen = occurrence;
    offscreen.world_from_local = Mat4::from_translation(Vec3::new(50.0, 0.0, 0.0));
    assert!(compute_scissor_rect(&offscreen, perspective * far_view, origin, extent).is_none());
}

#[test]
fn back_face_cut_plane_culling_handles_perspective_and_orthographic() {
    // Keep z <= 0: inward normal = (0, 0, -1), outward cap normal = (0, 0, +1).
    let plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    assert!(plane_is_front_facing(
        plane,
        Vec3::new(0.0, 0.0, 5.0),
        Vec3::NEG_Z,
        false
    ));
    assert!(!plane_is_front_facing(
        plane,
        Vec3::new(0.0, 0.0, -5.0),
        Vec3::Z,
        false
    ));
    assert!(plane_is_front_facing(plane, Vec3::ZERO, Vec3::NEG_Z, true));
    assert!(!plane_is_front_facing(plane, Vec3::ZERO, Vec3::Z, true));
}

#[test]
fn cap_job_budget_overflow_discloses_uncapped_without_blanking_frame() {
    // Place camera in the (+X, +Y, +Z) octant so 3 crop planes are front-facing per cube.
    // 700 cubes * 3 front-facing cap planes = 2100 > MAX_CAP_JOBS (2048).
    let mut app = App::new();
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [-0.5, -0.5, -0.5],
            half_extents: [0.5, 0.5, 0.5],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .insert_resource(CapCandidates::default())
        .insert_resource(CapRuntimeStatus::default())
        .insert_resource(SectionBoxState::default())
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .insert_resource(crop)
        .add_systems(Update, (sync_section_box_clipping, collect_caps).chain());
    register_surface_observers(&mut app);

    app.world_mut().spawn((
        Camera3d::default(),
        Camera::default(),
        Msaa::Sample4,
        Projection::Perspective(PerspectiveProjection::default()),
        GlobalTransform::from(Transform::from_xyz(5.0, 5.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y)),
    ));

    // All 700 occurrences share one cached closed cube mesh so qualification runs once.
    let shared_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let shared_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.6, 0.6, 0.6)));
    let mut entries = Vec::with_capacity(700);
    for i in 0..700 {
        let path = format!("/World/Cube{i}");
        let entity = app
            .world_mut()
            .spawn((
                Mesh3d(shared_mesh.clone()),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                MeshMaterial3d(shared_mat.clone()),
                ProjectedSourceMaterial(shared_mat.clone()),
                UsdPrimRef { path: path.clone() },
            ))
            .id();
        entries.push((SceneAnchor::active_session(&path), entity));
    }
    app.insert_resource(SceneAnchorIndex::from_test_entities(entries));

    for _ in 0..4 {
        app.update();
    }
    let candidates = app.world().resource::<CapCandidates>();
    let status = *app.world().resource::<CapRuntimeStatus>();
    assert!(status.supported);
    let total_jobs: usize = candidates
        .occurrences
        .iter()
        .map(|o| o.cap_planes.len())
        .sum();
    assert!(total_jobs > 0 && total_jobs <= MAX_CAP_JOBS);
    assert!(
        status.uncapped_surface_count > 0,
        "overflow occurrences beyond MAX_CAP_JOBS must be disclosed in uncapped_surface_count"
    );
}

#[test]
fn hover_picking_remains_active_with_caps_and_picks_solid_cap_faces() {
    let mut app = App::new();
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.0, 0.0, -0.5],
            half_extents: [2.0, 2.0, 0.5],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .insert_resource(CapCandidates::default())
        .insert_resource(CapRuntimeStatus::default())
        .insert_resource(SectionBoxState::default())
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(HoverPickStats::default())
        .insert_resource(PointClick::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .insert_resource(crop);
    let mut input = ViewportNavigationInput::default();
    input.focused = true;
    input.viewport_size = Vec2::new(200.0, 200.0);
    input.pointer_position = Some(Vec2::new(100.0, 100.0));
    app.insert_resource(input);
    app.add_systems(
        Update,
        (sync_section_box_clipping, collect_caps, update_hover_target).chain(),
    );
    register_surface_observers(&mut app);

    let mut camera = Camera::default();
    camera.computed.target_info = Some(bevy::camera::RenderTargetInfo {
        physical_size: UVec2::new(200, 200),
        scale_factor: 1.0,
    });
    let proj = PerspectiveProjection::default();
    camera.computed.clip_from_view = proj.get_clip_from_view();
    let cam_transform = Transform::from_xyz(0.0, 0.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        camera,
        RenderTarget::None {
            size: UVec2::new(200, 200),
        },
        Msaa::Sample4,
        Projection::Perspective(proj),
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.4, 0.6, 0.8)));
    spawn_solid(&mut app, "/World/Solid", mesh, material);

    for _ in 0..4 {
        app.update();
    }
    let hovered = app.world().resource::<HoveredTarget>();
    assert_eq!(
        hovered.anchor,
        Some(SceneAnchor::active_session("/World/Solid")),
        "hovering a solid section cap face must resolve its scene anchor"
    );
    let raw = hovered.raw_hit.as_ref().expect("geometric hit on cap face");
    assert!(
        raw.world_point[2].abs() < 1.0e-3,
        "ray must hit the z = 0 cut cap face, not the rear z = -1 wall: {:?}",
        raw.world_point
    );
}

#[test]
fn core3d_schedule_orders_section_caps_before_selection_outline() {
    use super::super::{SectionCapsPlugin, SectionCapsRenderSet};
    use crate::viewport::navigation::selection::{
        SelectionOutlinePlugin, SelectionOutlineRenderSet,
    };
    use bevy::app::SubApp;
    use bevy::core_pipeline::Core3d;
    use bevy::render::RenderApp;
    use bevy::shader::Shader;

    for outline_first in [true, false] {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()));
        app.init_asset::<Shader>();
        let mut render_sub_app = SubApp::new();
        render_sub_app.add_schedule(Core3d::base_schedule());
        app.insert_sub_app(RenderApp, render_sub_app);

        if outline_first {
            // Mirror production plugin registration order: SelectionOutlinePlugin before SectionCapsPlugin.
            app.add_plugins(SelectionOutlinePlugin);
            app.add_plugins(SectionCapsPlugin);
        } else {
            app.add_plugins(SectionCapsPlugin);
            app.add_plugins(SelectionOutlinePlugin);
        }

        let render_app = app.sub_app_mut(RenderApp);
        let (caps_pos, outline_pos) =
            render_app
                .world_mut()
                .schedule_scope(Core3d, |world, schedule| {
                    schedule
                        .initialize(world)
                        .expect("Core3d schedule must initialize cleanly");
                    let caps_keys = schedule
                        .graph()
                        .systems_in_set(SectionCapsRenderSet.intern())
                        .expect("SectionCapsRenderSet registered in Core3d")
                        .clone();
                    let outline_keys = schedule
                        .graph()
                        .systems_in_set(SelectionOutlineRenderSet.intern())
                        .expect("SelectionOutlineRenderSet registered in Core3d")
                        .clone();
                    assert!(
                        !caps_keys.is_empty(),
                        "SectionCapsRenderSet must contain render_caps"
                    );
                    assert!(
                        !outline_keys.is_empty(),
                        "SelectionOutlineRenderSet must contain render_outline"
                    );
                    let mut caps_index = None;
                    let mut outline_index = None;
                    for (index, (key, _)) in schedule
                        .systems()
                        .expect("initialized Core3d systems")
                        .enumerate()
                    {
                        if caps_keys.contains(&key) {
                            caps_index = Some(index);
                        }
                        if outline_keys.contains(&key) {
                            outline_index = Some(index);
                        }
                    }
                    (caps_index, outline_index)
                });

        let caps_index = caps_pos.expect("render_caps must be scheduled in Core3d");
        let outline_index = outline_pos.expect("render_outline must be scheduled in Core3d");
        assert!(
            caps_index < outline_index,
            "outline_first={outline_first}: render_caps (index {caps_index}) must run strictly before render_outline (index {outline_index}) in Core3d"
        );
    }
}

#[test]
fn hover_picking_preserves_exact_cap_world_point_at_large_offset() {
    let mut app = App::new();
    let offset = Vec3::new(0.0, 0.0, 0.0);
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.0, 0.0, -50.0],
            half_extents: [500.0, 500.0, 50.0],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .insert_resource(CapCandidates::default())
        .insert_resource(CapRuntimeStatus::default())
        .insert_resource(SectionBoxState::default())
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(HoverPickStats::default())
        .insert_resource(PointClick::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .insert_resource(crop);
    let mut input = ViewportNavigationInput::default();
    input.focused = true;
    input.viewport_size = Vec2::new(200.0, 200.0);
    input.pointer_position = Some(Vec2::new(100.0, 100.0));
    app.insert_resource(input);
    app.add_systems(
        Update,
        (sync_section_box_clipping, collect_caps, update_hover_target).chain(),
    );
    register_surface_observers(&mut app);

    let mut camera = Camera::default();
    camera.computed.target_info = Some(bevy::camera::RenderTargetInfo {
        physical_size: UVec2::new(200, 200),
        scale_factor: 1.0,
    });
    let proj = PerspectiveProjection::default();
    camera.computed.clip_from_view = proj.get_clip_from_view();
    // Place camera far along an oblique diagonal so f32 ray.get_point(t) incurs rounding error on z = 0.
    let cam_transform =
        Transform::from_xyz(33_333.0, 44_444.0, 77_777.0).looking_at(offset, Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        camera,
        RenderTarget::None {
            size: UVec2::new(200, 200),
        },
        Msaa::Sample4,
        Projection::Perspective(proj),
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(100.0));
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.4, 0.6, 0.8)));
    spawn_solid(&mut app, "/World/LargeOffsetSolid", mesh, material);

    for _ in 0..4 {
        app.update();
    }
    let hovered = app.world().resource::<HoveredTarget>();
    let raw = hovered.raw_hit.as_ref().expect("cap hit at large offset");
    assert!(
        raw.world_point[2].abs() < 1.0e-4,
        "hovered.raw_hit.world_point must carry exact f64 cap plane hit without f32 ray drift: {:?}",
        raw.world_point
    );
}

#[test]
fn point_click_and_rectangle_validation_remain_admitted_while_caps_are_active() {
    use crate::viewport::navigation::selection::{SelectedTargets, select_point_click};
    use crate::viewport::presentation::{ViewportCommandInbox, ViewportEventOutbox};
    use viewport_protocol::{PointerButtons, ViewportCommand, ViewportEvent};

    let mut app = App::new();
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.0, 0.0, -0.5],
            half_extents: [2.0, 2.0, 0.5],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .insert_resource(CapCandidates::default())
        .insert_resource(CapRuntimeStatus::default())
        .insert_resource(SectionBoxState::default())
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(HoverPickStats::default())
        .insert_resource(PointClick::default())
        .insert_resource(SelectedTargets::default())
        .insert_resource(ViewportCommandInbox::default())
        .insert_resource(ViewportEventOutbox::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .insert_resource(crop);
    let mut input = ViewportNavigationInput::default();
    input.focused = true;
    input.viewport_size = Vec2::new(200.0, 200.0);
    input.pointer_position = Some(Vec2::new(100.0, 100.0));
    app.insert_resource(input);
    app.add_systems(
        Update,
        (
            sync_section_box_clipping,
            collect_caps,
            update_hover_target,
            select_point_click,
        )
            .chain(),
    );
    register_surface_observers(&mut app);

    let mut camera = Camera::default();
    camera.computed.target_info = Some(bevy::camera::RenderTargetInfo {
        physical_size: UVec2::new(200, 200),
        scale_factor: 1.0,
    });
    let proj = PerspectiveProjection::default();
    camera.computed.clip_from_view = proj.get_clip_from_view();
    let cam_transform = Transform::from_xyz(0.0, 0.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        camera,
        RenderTarget::None {
            size: UVec2::new(200, 200),
        },
        Msaa::Sample4,
        Projection::Perspective(proj),
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(cube_mesh(1.0));
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.4, 0.6, 0.8)));
    spawn_solid(&mut app, "/World/SolidClick", mesh, material);

    for _ in 0..4 {
        app.update();
    }
    assert_eq!(app.world().resource::<CapCandidates>().occurrences.len(), 1);
    assert!(app.world().resource::<CapRuntimeStatus>().supported);
    assert_eq!(
        app.world().resource::<HoveredTarget>().anchor,
        Some(SceneAnchor::active_session("/World/SolidClick")),
        "hover over solid cap face must resolve before click"
    );

    // Issue a primary click directly on the cap face and verify selection command admission.
    {
        let mut nav = app.world_mut().resource_mut::<ViewportNavigationInput>();
        nav.record_button_state(PointerButtons {
            primary: true,
            secondary: false,
            auxiliary: false,
        });
        nav.record_button_state(PointerButtons {
            primary: false,
            secondary: false,
            auxiliary: false,
        });
        assert!(nav.classify_normal_head());
    }
    for _ in 0..2 {
        app.update();
    }
    let command = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .pop()
        .expect("clicking a solid section cap face must admit a selection command");
    assert!(
        matches!(
            command.command,
            ViewportCommand::SelectTarget { target: Some(ref anchor) }
                if anchor == &SceneAnchor::active_session("/World/SolidClick")
        ),
        "unexpected click command: {:?}",
        command.command
    );

    // Issue a through-rectangle drag while solid caps are active and confirm
    // no cap-lockout rejection is emitted into ViewportEventOutbox.
    {
        let mut nav = app.world_mut().resource_mut::<ViewportNavigationInput>();
        nav.pointer_position = Some(Vec2::new(20.0, 20.0));
        nav.record_button_state(PointerButtons {
            primary: true,
            secondary: false,
            auxiliary: false,
        });
        nav.pointer_position = Some(Vec2::new(180.0, 180.0));
        nav.record_button_state(PointerButtons {
            primary: false,
            secondary: false,
            auxiliary: false,
        });
        assert!(nav.classify_normal_head());
    }
    for _ in 0..2 {
        app.update();
    }
    let rejected_reasons: Vec<String> = app
        .world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .take_published()
        .into_iter()
        .filter_map(|envelope| match envelope.event {
            ViewportEvent::CommandRejected { reason, .. } => Some(reason),
            _ => None,
        })
        .collect();
    assert!(
        rejected_reasons
            .iter()
            .all(|reason| !reason.to_ascii_lowercase().contains("section cap")),
        "active section caps must not trigger cap-lockout rejection: {rejected_reasons:?}"
    );

    // Verify RectangleCommandValidation does not reject due to active section caps.
    let mut validation_state = bevy::ecs::system::SystemState::<
        crate::viewport::navigation::selection::rectangle_transaction::RectangleCommandValidation,
    >::new(app.world_mut());
    let validation = validation_state.get(app.world()).expect("validation param");
    let proof =
        crate::viewport::navigation::selection::rectangle_transaction::tests::proof_for_selection_revision(0);
    if let Err(reason) = validation.validate(&proof) {
        assert_ne!(
            reason, "Rectangle interaction is no longer admitted",
            "active section caps must not lock out rectangle validation"
        );
    }
}

fn axis_box_triangles(min: [f32; 3], max: [f32; 3]) -> Vec<[f32; 3]> {
    let [x0, y0, z0] = min;
    let [x1, y1, z1] = max;
    let p = [
        [x0, y0, z0],
        [x1, y0, z0],
        [x1, y1, z0],
        [x0, y1, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x1, y1, z1],
        [x0, y1, z1],
    ];
    let idx: [usize; 36] = [
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 1, 2, 6, 1, 6, 5, 2, 3, 7, 2, 7, 6,
        3, 0, 4, 3, 4, 7,
    ];
    idx.into_iter().map(|i| p[i]).collect()
}

fn position_bits(mesh: &Mesh) -> Vec<[u32; 3]> {
    mesh.try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .expect("position attribute lookup")
        .expect("position attribute present")
        .as_float3()
        .expect("float3 positions")
        .iter()
        .map(|p| [p[0].to_bits(), p[1].to_bits(), p[2].to_bits()])
        .collect()
}

#[test]
fn l_corner_seam_dust_walls_cap_during_drag_and_pick_above_unclipped_floor() {
    use super::super::picking::pick_section_caps_matching;
    use crate::viewport::navigation::section_box::{
        SectionBoxClipPlanes, SectionBoxFace, SectionBoxFaceDrag, resize_section_box_face,
    };

    // Initial crop box spans x in [-2, 6], y in [-1, 2.80], z in [-2, 6].
    let initial_pose = CropBoxPose {
        center: [2.0, 0.9, 2.0],
        half_extents: [4.0, 1.9, 4.0],
        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
    };
    let mut app = setup_cap_app(Msaa::Sample4, initial_pose);
    app.insert_resource(HoverPickStats::default())
        .insert_resource(PointClick::default())
        .add_systems(Update, update_hover_target.after(collect_caps));

    let mut input = ViewportNavigationInput::default();
    input.focused = true;
    input.viewport_size = Vec2::new(200.0, 200.0);
    input.pointer_position = Some(Vec2::new(100.0, 100.0));
    app.insert_resource(input);

    let cam_entity = app
        .world_mut()
        .query_filtered::<Entity, With<Camera3d>>()
        .single(app.world())
        .expect("camera");
    let mut camera = Camera::default();
    camera.computed.target_info = Some(bevy::camera::RenderTargetInfo {
        physical_size: UVec2::new(200, 200),
        scale_factor: 1.0,
    });
    let proj = PerspectiveProjection::default();
    camera.computed.clip_from_view = proj.get_clip_from_view();
    let cam_transform =
        Transform::from_xyz(2.0, 8.0, 0.1).looking_at(Vec3::new(2.0, 0.0, 0.1), Vec3::NEG_Z);
    app.world_mut().entity_mut(cam_entity).insert((
        camera,
        RenderTarget::None {
            size: UVec2::new(200, 200),
        },
        Projection::Perspective(proj),
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    // Two 200mm walls forming an L-corner with face-split near-zero seam dust (-4.034e-24 / -2.017e-24).
    let mut wall_a_tris = axis_box_triangles([0.0, 0.0, 0.0], [4.0, 3.0, 0.2]);
    for vertex in &mut wall_a_tris[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }
    for vertex in &mut wall_a_tris[12..18] {
        if vertex[1] == 0.0 {
            vertex[1] = -2.017e-24_f32;
        }
    }
    let mut wall_b_tris = axis_box_triangles([0.0, 0.0, 0.2], [0.2, 3.0, 4.0]);
    for vertex in &mut wall_b_tris[30..36] {
        if vertex[0] == 0.0 {
            vertex[0] = -4.034e-24_f32;
        }
    }
    let floor_tris = axis_box_triangles([-1.0, -0.3, -1.0], [5.0, 0.0, 5.0]);

    let wall_a_mesh_data = mesh_from_triangles(wall_a_tris);
    let wall_b_mesh_data = mesh_from_triangles(wall_b_tris);
    let wall_a_bits_before = position_bits(&wall_a_mesh_data);
    let wall_b_bits_before = position_bits(&wall_b_mesh_data);

    let wall_a_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(wall_a_mesh_data);
    let wall_b_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(wall_b_mesh_data);
    let floor_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(mesh_from_triangles(floor_tris));
    let wall_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.8, 0.8, 0.8)));
    let floor_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::from_color(Color::srgb(0.4, 0.4, 0.4)));

    let wall_a = app
        .world_mut()
        .spawn((
            Mesh3d(wall_a_mesh.clone()),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(wall_mat.clone()),
            ProjectedSourceMaterial(wall_mat.clone()),
            UsdPrimRef {
                path: "/World/WallA".to_owned(),
            },
        ))
        .id();
    let wall_b = app
        .world_mut()
        .spawn((
            Mesh3d(wall_b_mesh.clone()),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(wall_mat.clone()),
            ProjectedSourceMaterial(wall_mat),
            UsdPrimRef {
                path: "/World/WallB".to_owned(),
            },
        ))
        .id();
    let floor = app
        .world_mut()
        .spawn((
            Mesh3d(floor_mesh),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            MeshMaterial3d(floor_mat.clone()),
            ProjectedSourceMaterial(floor_mat),
            UsdPrimRef {
                path: "/World/FloorSlab".to_owned(),
            },
        ))
        .id();
    app.insert_resource(SceneAnchorIndex::from_test_entities(vec![
        (SceneAnchor::active_session("/World/WallA"), wall_a),
        (SceneAnchor::active_session("/World/WallB"), wall_b),
        (SceneAnchor::active_session("/World/FloorSlab"), floor),
    ]));

    // Simulate active +Y face drag from y = 2.80 down to cut_y = 2.60 m.
    {
        let mut crop_res = app.world_mut().resource_mut::<ViewportCrop>();
        let start_transform = crop_res.box_pose.transform;
        let dragged = resize_section_box_face(start_transform, SectionBoxFace::PositiveY, -0.20);
        crop_res.box_pose.face_drag = Some(SectionBoxFaceDrag {
            face: SectionBoxFace::PositiveY,
            start_transform,
        });
        crop_res.box_pose.transform = dragged;
        crop_res.box_pose.clip_planes = SectionBoxClipPlanes::from_transform(dragged);
        crop_res.box_pose.revision = crop_res.box_pose.revision.saturating_add(1);
    }
    for _ in 0..4 {
        app.update();
    }
    let drag_status = *app.world().resource::<CapRuntimeStatus>();
    assert!(drag_status.supported);
    assert_eq!(
        drag_status.capped_occurrence_count, 2,
        "both L-corner walls must cap during active +Y drag"
    );
    assert_eq!(
        drag_status.uncapped_surface_count, 0,
        "zero uncapped surfaces expected during active +Y drag"
    );
    assert_eq!(app.world().resource::<CapCandidates>().occurrences.len(), 2);

    // Settle the drag at the same y = 2.60 m plane.
    {
        let mut crop_res = app.world_mut().resource_mut::<ViewportCrop>();
        crop_res.box_pose.face_drag = None;
        crop_res.box_pose.revision = crop_res.box_pose.revision.saturating_add(1);
    }
    for _ in 0..4 {
        app.update();
    }
    let settled_status = *app.world().resource::<CapRuntimeStatus>();
    assert!(settled_status.supported);
    assert_eq!(
        settled_status.capped_occurrence_count, 2,
        "both L-corner walls must remain capped when settled at y = 2.60"
    );
    assert_eq!(
        settled_status.uncapped_surface_count, 0,
        "zero uncapped surfaces expected when settled at y = 2.60"
    );
    let candidates = app.world().resource::<CapCandidates>();
    assert_eq!(candidates.occurrences.len(), 2);
    assert!(
        candidates
            .occurrences
            .iter()
            .all(|occ| occ.pick_entity != floor),
        "unclipped floor slab must not be listed as a capped occurrence"
    );

    // Direct analytical cap picking resolves each wall prim at y = 2.60, not the floor below.
    let hit_a = pick_section_caps_matching(
        candidates,
        Ray3d::new(Vec3::new(2.0, 8.0, 0.1), Dir3::NEG_Y),
        |_| true,
    )
    .expect("ray over WallA must hit its section cap");
    assert_eq!(hit_a.pick_entity, wall_a);
    assert!((hit_a.world_point.y - 2.60).abs() < 1.0e-3);
    assert!(hit_a.normal.distance(Vec3::Y) < 1.0e-4);

    let hit_b = pick_section_caps_matching(
        candidates,
        Ray3d::new(Vec3::new(0.1, 8.0, 2.0), Dir3::NEG_Y),
        |_| true,
    )
    .expect("ray over WallB must hit its section cap");
    assert_eq!(hit_b.pick_entity, wall_b);
    assert!((hit_b.world_point.y - 2.60).abs() < 1.0e-3);
    assert!(hit_b.normal.distance(Vec3::Y) < 1.0e-4);

    // Verify full hover-pick pipeline resolves WallA, then WallB (never the floor slab).
    let hovered_a = app.world().resource::<HoveredTarget>();
    assert_eq!(
        hovered_a.anchor,
        Some(SceneAnchor::active_session("/World/WallA")),
        "hover over WallA cap must resolve WallA, not floor slab"
    );
    let raw_a = hovered_a.raw_hit.as_ref().expect("WallA cap raw hit");
    assert!(
        (raw_a.world_point[1] - 2.60).abs() < 1.0e-3,
        "expected cap hit at y = 2.60, got {:?}",
        raw_a.world_point
    );

    let cam_b =
        Transform::from_xyz(0.1, 8.0, 2.0).looking_at(Vec3::new(0.1, 0.0, 2.0), Vec3::NEG_Z);
    app.world_mut()
        .entity_mut(cam_entity)
        .insert((cam_b, GlobalTransform::from(cam_b)));
    for _ in 0..2 {
        app.update();
    }
    let hovered_b = app.world().resource::<HoveredTarget>();
    assert_eq!(
        hovered_b.anchor,
        Some(SceneAnchor::active_session("/World/WallB")),
        "hover over WallB cap must resolve WallB, not floor slab"
    );
    let raw_b = hovered_b.raw_hit.as_ref().expect("WallB cap raw hit");
    assert!(
        (raw_b.world_point[1] - 2.60).abs() < 1.0e-3,
        "expected cap hit at y = 2.60, got {:?}",
        raw_b.world_point
    );

    // Source Assets<Mesh> vertex buffers must remain bit-for-bit untouched.
    let meshes = app.world().resource::<Assets<Mesh>>();
    assert_eq!(
        position_bits(meshes.get(&wall_a_mesh).expect("WallA mesh")),
        wall_a_bits_before,
        "source WallA Mesh vertex positions must remain bit-for-bit immutable"
    );
    assert_eq!(
        position_bits(meshes.get(&wall_b_mesh).expect("WallB mesh")),
        wall_b_bits_before,
        "source WallB Mesh vertex positions must remain bit-for-bit immutable"
    );
}
