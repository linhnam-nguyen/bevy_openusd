//! Integration tests for `GeomSubset` (`familyName == "materialBind"`,
//! `elementType == "face"`) multi-material projection, mesh splitting,
//! skinning synchronization, and live reprojection.

use std::path::Path;

use bevy::asset::Assets;
use bevy::image::Image;
use bevy::mesh::skinning::{SkinnedMesh, SkinnedMeshInverseBindposes};
use bevy::mesh::{Mesh, Mesh3d};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use bevy::render::render_resource::TextureFormat;
use openusd::usd::Stage;
use openusd::vt::Value;
use usd_bevy::route::geom::{DeferHiddenSourceMeshes, DeferredSourceMesh, UsdLocalExtent};
use usd_bevy::route::material::{
    MaterialProjectionProvenance, MaterialProjectionStatus, ProjectedSourceMaterial,
    UsdTextureCache, archive_paths_for_stage,
};
use usd_bevy::{
    ExtendedSkinMaterial, ExtendedSkinMesh, LiveStage, LiveStagePlugin, PerformanceCounters,
    PrimEntities, ProgressiveProjectionState, ProjectionReadiness, StageTime, UsdMeshSubsetPart,
    UsdPlugin, UsdPrimRef, UsdSnippet,
};

fn build_app_for_stage(stage: Stage) -> App {
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<ExtendedSkinMaterial>>()
        .init_resource::<Assets<SkinnedMeshInverseBindposes>>();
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
        ProjectionReadiness::Ready
    );
    app
}

fn find_prim_entity(world: &mut World, prim_path: &str) -> Entity {
    let mut query = world.query::<(Entity, &UsdPrimRef)>();
    query
        .iter(world)
        .find_map(|(entity, prim)| (prim.path == prim_path).then_some(entity))
        .unwrap_or_else(|| panic!("expected entity for prim {prim_path}"))
}

fn subset_children(world: &World, parent: Entity) -> Vec<(Entity, UsdMeshSubsetPart)> {
    world
        .get::<Children>(parent)
        .into_iter()
        .flat_map(|children| children.iter())
        .filter_map(|child| {
            let part = world.get::<UsdMeshSubsetPart>(child)?.clone();
            Some((child, part))
        })
        .collect()
}

#[test]
fn single_material_bind_subset_covering_all_faces_resolves_on_parent_entity() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "RedMat" {
    token outputs:surface.connect = </RedMat/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.9, 0.1, 0.2)
        token outputs:surface
    }
}
def Mesh "Quad" {
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    def GeomSubset "AllFaces" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0, 1]
        rel material:binding = </RedMat>
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    let quad = find_prim_entity(app.world_mut(), "/Quad");

    // Single effective material stays directly on the parent entity without extra split children.
    assert!(subset_children(app.world(), quad).is_empty());
    assert!(app.world().get::<Mesh3d>(quad).is_some());
    assert!(app.world().get::<ProjectedSourceMaterial>(quad).is_some());
    let mat_handle = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(quad)
        .expect("material bound on parent")
        .0;
    let mat = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(mat_handle)
        .expect("material asset exists");
    let color = mat.base_color.to_srgba();
    assert!((color.red - 0.9).abs() < 1e-4);
    assert!((color.green - 0.1).abs() < 1e-4);
    assert!((color.blue - 0.2).abs() < 1e-4);
    assert_eq!(
        app.world()
            .resource::<MaterialProjectionProvenance>()
            .status("/Quad"),
        Some(MaterialProjectionStatus::AuthoredConversion)
    );
    // GeomSubset prim itself must not carry a duplicate Mesh3d or MeshMaterial3d.
    let subset_prim = find_prim_entity(app.world_mut(), "/Quad/AllFaces");
    assert!(app.world().get::<Mesh3d>(subset_prim).is_none());
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(subset_prim)
            .is_none()
    );
}

#[test]
fn multi_subset_mesh_splits_into_parts_with_unbound_remainder_and_tight_extents() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "RedMat" {
    token outputs:surface.connect = </RedMat/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.9, 0.1, 0.1)
        token outputs:surface
    }
}
def Material "GreenMat" {
    token outputs:surface.connect = </GreenMat/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.1, 0.8, 0.2)
        token outputs:surface
    }
}
def Material "BlueMat" {
    token outputs:surface.connect = </BlueMat/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.1, 0.2, 0.9)
        token outputs:surface
    }
}
def Mesh "Strip" (prepend apiSchemas = ["MaterialBindingAPI"]) {
    rel material:binding = </BlueMat>
    int[] faceVertexCounts = [3, 3, 3]
    int[] faceVertexIndices = [0, 1, 2, 3, 4, 5, 6, 7, 8]
    point3f[] points = [
        (0, 0, 0), (1, 0, 0), (0, 1, 0),
        (10, 0, 0), (11, 0, 0), (10, 1, 0),
        (20, 0, 0), (21, 0, 0), (20, 1, 0)
    ]
    def GeomSubset "PartA" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0]
        rel material:binding = </RedMat>
    }
    def GeomSubset "PartB" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [1]
        rel material:binding = </GreenMat>
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    let strip = find_prim_entity(app.world_mut(), "/Strip");

    // Parent delegates rendering to split subset parts without creating duplicate UsdPrimRef rows.
    assert!(app.world().get::<Mesh3d>(strip).is_none());
    let parts = subset_children(app.world(), strip);
    assert_eq!(parts.len(), 3, "expected 2 subsets + 1 remainder part");

    for (child, part) in &parts {
        assert!(
            app.world().get::<UsdPrimRef>(*child).is_none(),
            "subset render parts must not carry UsdPrimRef"
        );
        assert_eq!(part.mesh_path.as_ref(), "/Strip");
        let mesh_handle = &app.world().get::<Mesh3d>(*child).expect("part Mesh3d").0;
        let mesh = app
            .world()
            .resource::<Assets<Mesh>>()
            .get(mesh_handle)
            .expect("part mesh asset");
        assert_eq!(
            mesh.indices().expect("indexed").len(),
            3,
            "each part has 1 triangle"
        );
        let mat_handle = &app
            .world()
            .get::<MeshMaterial3d<StandardMaterial>>(*child)
            .expect("part material")
            .0;
        let mat = app
            .world()
            .resource::<Assets<StandardMaterial>>()
            .get(mat_handle)
            .expect("material asset");
        let color = mat.base_color.to_srgba();
        let extent = app
            .world()
            .get::<UsdLocalExtent>(*child)
            .expect("tight local extent");
        match part.subset_path.as_deref() {
            Some("/Strip/PartA") => {
                assert!((color.red - 0.9).abs() < 1e-4);
                assert_eq!(extent.min, [0.0, 0.0, 0.0]);
                assert_eq!(extent.max, [1.0, 1.0, 0.0]);
            }
            Some("/Strip/PartB") => {
                assert!((color.green - 0.8).abs() < 1e-4);
                assert_eq!(extent.min, [10.0, 0.0, 0.0]);
                assert_eq!(extent.max, [11.0, 1.0, 0.0]);
            }
            None => {
                assert!((color.blue - 0.9).abs() < 1e-4);
                assert_eq!(extent.min, [20.0, 0.0, 0.0]);
                assert_eq!(extent.max, [21.0, 1.0, 0.0]);
            }
            other => panic!("unexpected subset_path {other:?}"),
        }
    }
    assert_eq!(
        app.world()
            .resource::<MaterialProjectionProvenance>()
            .status("/Strip"),
        Some(MaterialProjectionStatus::AuthoredConversion)
    );
}

#[test]
fn partial_subset_without_parent_binding_marks_fallback_while_keeping_subset_material() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "RedMat" {
    token outputs:surface.connect = </RedMat/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.85, 0.15, 0.1)
        token outputs:surface
    }
}
def Mesh "Partial" {
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 3, 4, 5]
    point3f[] points = [
        (0, 0, 0), (1, 0, 0), (0, 1, 0),
        (2, 0, 0), (3, 0, 0), (2, 1, 0)
    ]
    def GeomSubset "BoundHalf" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0]
        rel material:binding = </RedMat>
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    let partial = find_prim_entity(app.world_mut(), "/Partial");
    let parts = subset_children(app.world(), partial);
    assert_eq!(parts.len(), 2);
    let (bound_entity, _) = parts
        .iter()
        .find(|(_, part)| part.subset_path.as_deref() == Some("/Partial/BoundHalf"))
        .expect("bound subset part");
    let mat_handle = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(*bound_entity)
        .expect("bound part material")
        .0;
    let color = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(mat_handle)
        .expect("material")
        .base_color
        .to_srgba();
    assert!((color.red - 0.85).abs() < 1e-4);
    assert_eq!(
        app.world()
            .resource::<MaterialProjectionProvenance>()
            .status("/Partial"),
        Some(MaterialProjectionStatus::Fallback)
    );
}

#[test]
fn live_shader_and_subset_binding_edits_reproject_and_collapse_cleanly() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "MatA" {
    token outputs:surface.connect = </MatA/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.9, 0.1, 0.1)
        token outputs:surface
    }
}
def Material "MatB" {
    token outputs:surface.connect = </MatB/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.1, 0.9, 0.1)
        token outputs:surface
    }
}
def Mesh "TwoFace" {
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    def GeomSubset "SubA" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0]
        rel material:binding = </MatA>
    }
    def GeomSubset "SubB" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [1]
        rel material:binding = </MatB>
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    let mesh_entity = find_prim_entity(app.world_mut(), "/TwoFace");
    assert_eq!(subset_children(app.world(), mesh_entity).len(), 2);

    // 1. Live edit on MatA/Shader.inputs:diffuseColor -> SubA updates in place.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim(openusd::sdf::path("/MatA/Shader").unwrap())
            .expect("shader prim")
            .attribute("inputs:diffuseColor")
            .set(Value::Vec3f(openusd::gf::Vec3f {
                x: 0.2,
                y: 0.3,
                z: 0.95,
            }))
            .expect("edit diffuseColor");
    }
    app.update();

    let parts = subset_children(app.world(), mesh_entity);
    let (sub_a, _) = parts
        .iter()
        .find(|(_, part)| part.subset_path.as_deref() == Some("/TwoFace/SubA"))
        .expect("SubA part");
    let mat_a_handle = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(*sub_a)
        .expect("SubA material")
        .0;
    let color_a = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(mat_a_handle)
        .expect("MatA asset")
        .base_color
        .to_srgba();
    assert!((color_a.blue - 0.95).abs() < 1e-4);

    // 2. Rebind SubB to MatA -> both subsets now share one material, collapsing back to parent Mesh3d.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim(openusd::sdf::path("/TwoFace/SubB").unwrap())
            .expect("SubB prim")
            .relationship("material:binding")
            .set_targets([openusd::sdf::path("/MatA").unwrap()])
            .expect("rebind SubB to MatA");
    }
    app.update();

    assert!(
        subset_children(app.world(), mesh_entity).is_empty(),
        "collapsing to one effective binding must despawn split subset parts"
    );
    assert!(app.world().get::<Mesh3d>(mesh_entity).is_some());
    let unified_handle = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(mesh_entity)
        .expect("unified parent material")
        .0;
    let unified_color = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(unified_handle)
        .expect("unified material asset")
        .base_color
        .to_srgba();
    assert!((unified_color.blue - 0.95).abs() < 1e-4);
}

#[test]
fn skinned_multi_subset_mesh_attaches_skinning_to_every_subset_part() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
(
    startTimeCode = 0
    endTimeCode = 10
)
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
def SkelRoot "Root" {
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
        rel skel:animationSource = </Root/Anim>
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
    def Mesh "SkinMesh" (prepend apiSchemas = ["SkelBindingAPI"]) {
        rel skel:skeleton = </Root/Skel>
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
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
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    let skin_mesh = find_prim_entity(app.world_mut(), "/Root/SkinMesh");
    let parts = subset_children(app.world(), skin_mesh);
    assert_eq!(parts.len(), 2);

    for (child, _) in &parts {
        let skinned = app
            .world()
            .get::<SkinnedMesh>(*child)
            .expect("each split subset child receives SkinnedMesh");
        assert_eq!(skinned.joints.len(), 2);
        let mesh_handle = &app.world().get::<Mesh3d>(*child).expect("part Mesh3d").0;
        let mesh = app
            .world()
            .resource::<Assets<Mesh>>()
            .get(mesh_handle)
            .expect("part mesh");
        assert!(mesh.contains_attribute(Mesh::ATTRIBUTE_JOINT_INDEX));
        assert!(mesh.contains_attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT));
    }

    // Advance StageTime and verify joint entity transform moves.
    app.world_mut().resource_mut::<StageTime>().current = 10.0;
    app.update();
    let tip_joint = app
        .world()
        .get::<SkinnedMesh>(parts[0].0)
        .expect("skinned")
        .joints[1];
    let tip_transform = app
        .world()
        .get::<Transform>(tip_joint)
        .expect("joint transform");
    assert!((tip_transform.translation.y - 2.0).abs() < 1e-4);
}

#[test]
fn hummingbird_usdz_wing_subsets_transparency_and_pbr_packing_project_faithfully() {
    let fixture = usd_support::resolve_asset_path("external/hummingbird.usdz");
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(fixture.to_str().expect("fixture path is valid"))
        .expect("open hummingbird.usdz");
    let archives = archive_paths_for_stage(&stage, &fixture).expect("archive closure");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<ExtendedSkinMaterial>>()
        .init_resource::<Assets<SkinnedMeshInverseBindposes>>();
    app.world_mut()
        .resource_mut::<UsdTextureCache>()
        .replace_active_archives(archives);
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
        ProjectionReadiness::Ready
    );

    // Every single Mesh prim in hummingbird.usdz must project with AuthoredConversion (zero fallback).
    let mesh_paths: Vec<(String, Entity)> = {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        let stage = &live.stage;
        let mut out = Vec::new();
        let _ = stage.traverse(openusd::usd::PrimPredicate::default(), |path| {
            if stage
                .prim(path.clone())
                .ok()
                .and_then(|p| p.type_name().ok().flatten())
                .as_deref()
                == Some("Mesh")
            {
                let paths = app.world().resource::<usd_bevy::PathStore>();
                let map = app.world().resource::<PrimEntities>();
                if let Some(entity) = map.entity(paths, path.as_str()) {
                    out.push((path.as_str().to_owned(), entity));
                }
            }
        });
        out
    };
    assert_eq!(mesh_paths.len(), 41);

    let provenance = app.world().resource::<MaterialProjectionProvenance>();
    for (path, _) in &mesh_paths {
        assert_eq!(
            provenance.status(path),
            Some(MaterialProjectionStatus::AuthoredConversion),
            "mesh {path} must not fall back to gray placeholder"
        );
    }

    // Verify wing_blur_left and wing_blur_right (subset-bound alpha-blended translucent wings).
    for wing_path in [
        "/hummingbird_anim_hover_idle_long/hummingbird_rig/hummingbird_skinned_mesh/geom/wing_blur_left",
        "/hummingbird_anim_hover_idle_long/hummingbird_rig/hummingbird_skinned_mesh/geom/wing_blur_right",
    ] {
        let wing = find_prim_entity(app.world_mut(), wing_path);
        assert!(app.world().get::<Mesh3d>(wing).is_some());
        assert!(app.world().get::<SkinnedMesh>(wing).is_some());
        let mat_handle = &app
            .world()
            .get::<MeshMaterial3d<StandardMaterial>>(wing)
            .expect("wing StandardMaterial")
            .0;
        let mat = app
            .world()
            .resource::<Assets<StandardMaterial>>()
            .get(mat_handle)
            .expect("wing material asset");
        assert_eq!(mat.alpha_mode, AlphaMode::Blend);
        let tex_handle = mat
            .base_color_texture
            .as_ref()
            .expect("wing blur must bind RGBA base_color_texture");
        let image = app
            .world()
            .resource::<Assets<Image>>()
            .get(tex_handle)
            .expect("wing blur image asset");
        assert_eq!(
            image.texture_descriptor.format,
            TextureFormat::Rgba8UnormSrgb
        );
        let bytes = image.data.as_ref().expect("image bytes");
        let (min_a, max_a) = bytes
            .chunks_exact(4)
            .take(4096 * 4096)
            .fold((255u8, 0u8), |(lo, hi), px| (lo.min(px[3]), hi.max(px[3])));
        assert!(
            min_a < 16 && max_a > 200,
            "wing blur alpha channel must preserve smooth transparency (got {min_a}..{max_a})"
        );
    }

    // Verify body mesh packs linear roughness (G) and metallic (B) textures alongside albedo/normal/AO.
    let body = find_prim_entity(
        app.world_mut(),
        "/hummingbird_anim_hover_idle_long/hummingbird_rig/hummingbird_skinned_mesh/geom/body",
    );
    assert!(app.world().get::<Mesh3d>(body).is_some());
    let skinned_count = app
        .world_mut()
        .query::<&SkinnedMesh>()
        .iter(app.world())
        .count();
    let has_body_skinned = app.world().get::<SkinnedMesh>(body).is_some();
    assert!(
        has_body_skinned || skinned_count > 0,
        "expected skinned meshes (body_skinned={has_body_skinned}, skinned_count={skinned_count})"
    );
    let body_base: StandardMaterial = if let Some(ext) = app
        .world()
        .get::<MeshMaterial3d<ExtendedSkinMaterial>>(body)
    {
        assert!(app.world().get::<ExtendedSkinMesh>(body).is_some());
        app.world()
            .resource::<Assets<ExtendedSkinMaterial>>()
            .get(&ext.0)
            .expect("body extended material")
            .base
            .clone()
    } else {
        let std_mat = app
            .world()
            .get::<MeshMaterial3d<StandardMaterial>>(body)
            .expect("body StandardMaterial");
        app.world()
            .resource::<Assets<StandardMaterial>>()
            .get(&std_mat.0)
            .expect("body standard material")
            .clone()
    };
    assert_eq!(body_base.alpha_mode, AlphaMode::Opaque);
    assert!(body_base.base_color_texture.is_some());
    assert!(body_base.normal_map_texture.is_some());
    assert!(body_base.occlusion_texture.is_some());
    assert_eq!(body_base.perceptual_roughness, 1.0);
    assert_eq!(body_base.metallic, 1.0);
    let mr_handle = body_base
        .metallic_roughness_texture
        .as_ref()
        .expect("body must pack metallic_roughness_texture");
    let mr_image = app
        .world()
        .resource::<Assets<Image>>()
        .get(mr_handle)
        .expect("mr image asset");
    assert_eq!(
        mr_image.texture_descriptor.format,
        TextureFormat::Rgba8Unorm
    );
    let mr_bytes = mr_image.data.as_ref().expect("mr bytes");
    let (r_min, g_min, g_max, b_min, b_max) = mr_bytes.chunks_exact(4).take(4096 * 4096).fold(
        (255u8, 255u8, 0u8, 255u8, 0u8),
        |(r, glo, ghi, blo, bhi), px| {
            (
                r.min(px[0]),
                glo.min(px[1]),
                ghi.max(px[1]),
                blo.min(px[2]),
                bhi.max(px[2]),
            )
        },
    );
    assert_eq!(
        r_min, 255,
        "packed metallic_roughness R channel must stay neutral 255"
    );
    assert!(
        g_max > g_min && b_max > b_min,
        "packed roughness (G={g_min}..{g_max}) and metallic (B={b_min}..{b_max}) must both carry texture variation"
    );

    // Confirm StageTime scrubbing updates skinned skeleton without error.
    let tex_stats = app.world().resource::<UsdTextureCache>().stats();
    assert!(tex_stats.decode_calls > 0);
    app.world_mut().resource_mut::<StageTime>().current = 120.0;
    app.update();
}

#[test]
fn noria_usdz_multi_subset_meshes_split_without_fallback() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../TestSpaces/TestUSDs/NORIA_900.usdz");
    if !fixture.exists() {
        return;
    }
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&fixture.to_string_lossy())
        .expect("open NORIA_900.usdz");
    let archives = archive_paths_for_stage(&stage, &fixture).expect("archive closure");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<ExtendedSkinMaterial>>()
        .init_resource::<Assets<SkinnedMeshInverseBindposes>>();
    app.world_mut()
        .resource_mut::<UsdTextureCache>()
        .replace_active_archives(archives);
    app.world_mut().insert_non_send(LiveStage::new(stage));
    for _ in 0..256 {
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
        ProjectionReadiness::Ready
    );

    let mut split_owners = 0usize;
    let mut query = app.world_mut().query::<(Entity, &UsdMeshSubsetPart)>();
    let mut parent_paths = std::collections::HashSet::new();
    for (entity, part) in query.iter(app.world()) {
        assert!(app.world().get::<Mesh3d>(entity).is_some());
        assert!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .is_some()
        );
        parent_paths.insert(part.mesh_path.clone());
    }
    split_owners += parent_paths.len();
    assert!(
        split_owners >= 5,
        "NORIA_900.usdz should split its multi-material meshes (found {split_owners})"
    );
    let provenance = app.world().resource::<MaterialProjectionProvenance>();
    for path in &parent_paths {
        assert_eq!(
            provenance.status(path),
            Some(MaterialProjectionStatus::AuthoredConversion),
            "split mesh {path} must resolve authored subset materials"
        );
    }
}

fn assert_gpu_skinned_mesh_intact(world: &World, entity: Entity, label: &str) {
    let skinned = world
        .get::<SkinnedMesh>(entity)
        .unwrap_or_else(|| panic!("{label} must retain SkinnedMesh"));
    assert_eq!(skinned.joints.len(), 2, "{label} must keep both joints");
    let mesh_handle = &world
        .get::<Mesh3d>(entity)
        .unwrap_or_else(|| panic!("{label} must retain Mesh3d"))
        .0;
    let mesh = world
        .resource::<Assets<Mesh>>()
        .get(mesh_handle)
        .unwrap_or_else(|| panic!("{label} mesh asset must exist"));
    assert!(
        mesh.contains_attribute(Mesh::ATTRIBUTE_JOINT_INDEX),
        "{label} mesh must retain ATTRIBUTE_JOINT_INDEX"
    );
    assert!(
        mesh.contains_attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT),
        "{label} mesh must retain ATTRIBUTE_JOINT_WEIGHT"
    );
}

#[test]
fn live_sparse_geom_subset_edits_preserve_skinning_across_split_and_collapse() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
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
def SkelRoot "Root" {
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
        rel skel:animationSource = </Root/Anim>
    }
    def SkelAnimation "Anim" {
        uniform token[] joints = ["Root", "Root/Tip"]
        float3[] translations.timeSamples = {
            0: [(0, 0, 0), (0, 1, 0)],
            10: [(0, 0, 0), (0, 2, 0)],
            20: [(0, 0, 0), (0, 3, 0)]
        }
        quatf[] rotations = [(1, 0, 0, 0), (1, 0, 0, 0)]
        half3[] scales = [(1, 1, 1), (1, 1, 1)]
    }
    def Mesh "SkinMesh" (prepend apiSchemas = ["SkelBindingAPI"]) {
        rel skel:skeleton = </Root/Skel>
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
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
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    app.world_mut().insert_resource(PerformanceCounters {
        enabled: true,
        ..Default::default()
    });
    let skin_mesh = find_prim_entity(app.world_mut(), "/Root/SkinMesh");

    // 1. Pure shader parameter edit on a skinned split mesh must NOT rebuild skeletons.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim(openusd::sdf::path("/MatA/Shader").unwrap())
            .expect("shader prim")
            .attribute("inputs:diffuseColor")
            .set(Value::Vec3f(openusd::gf::Vec3f {
                x: 0.2,
                y: 0.85,
                z: 0.2,
            }))
            .expect("edit diffuseColor");
    }
    app.update();
    assert_eq!(
        app.world()
            .resource::<PerformanceCounters>()
            .animation_runtime_rebuilds,
        0,
        "material-only edit must not rebuild native animation runtime"
    );
    let parts = subset_children(app.world(), skin_mesh);
    assert_eq!(parts.len(), 2);
    for (child, _) in &parts {
        assert_gpu_skinned_mesh_intact(app.world(), *child, "shader-edited subset child");
    }

    // 2. Sparse Split -> Split GeomSubset.indices edit must preserve GPU skinning.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim(openusd::sdf::path("/Root/SkinMesh/Lower").unwrap())
            .expect("Lower subset")
            .attribute("indices")
            .set(Value::IntVec(vec![1]))
            .expect("edit Lower indices");
        live.stage
            .prim(openusd::sdf::path("/Root/SkinMesh/Upper").unwrap())
            .expect("Upper subset")
            .attribute("indices")
            .set(Value::IntVec(vec![0]))
            .expect("edit Upper indices");
    }
    app.world_mut().resource_mut::<StageTime>().current = 10.0;
    app.update();
    let parts = subset_children(app.world(), skin_mesh);
    assert_eq!(parts.len(), 2);
    for (child, _) in &parts {
        assert_gpu_skinned_mesh_intact(app.world(), *child, "indices-edited subset child");
    }
    let tip_joint = app
        .world()
        .get::<SkinnedMesh>(parts[0].0)
        .expect("skinned after indices edit")
        .joints[1];
    assert!(
        (app.world()
            .get::<Transform>(tip_joint)
            .expect("tip joint transform")
            .translation
            .y
            - 2.0)
            .abs()
            < 1e-4
    );

    // 3. Sparse Split -> Single collapse via GeomSubset material:binding unification.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim(openusd::sdf::path("/Root/SkinMesh/Upper").unwrap())
            .expect("Upper subset")
            .relationship("material:binding")
            .set_targets([openusd::sdf::path("/MatA").unwrap()])
            .expect("rebind Upper to MatA");
    }
    app.world_mut().resource_mut::<StageTime>().current = 20.0;
    app.update();
    assert!(
        subset_children(app.world(), skin_mesh).is_empty(),
        "collapsing bindings must despawn subset children"
    );
    assert_gpu_skinned_mesh_intact(app.world(), skin_mesh, "collapsed parent skin mesh");
    let tip_joint = app
        .world()
        .get::<SkinnedMesh>(skin_mesh)
        .expect("parent skinned after collapse")
        .joints[1];
    assert!(
        (app.world()
            .get::<Transform>(tip_joint)
            .expect("tip joint transform")
            .translation
            .y
            - 3.0)
            .abs()
            < 1e-4
    );

    // 4. Sparse Single -> Split divergence via GeomSubset material:binding edit.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim(openusd::sdf::path("/Root/SkinMesh/Upper").unwrap())
            .expect("Upper subset")
            .relationship("material:binding")
            .set_targets([openusd::sdf::path("/MatB").unwrap()])
            .expect("rebind Upper to MatB");
    }
    app.world_mut().resource_mut::<StageTime>().current = 10.0;
    app.update();
    assert!(
        app.world().get::<Mesh3d>(skin_mesh).is_none()
            && app.world().get::<SkinnedMesh>(skin_mesh).is_none(),
        "split parent must strip parent renderable and SkinnedMesh"
    );
    let parts = subset_children(app.world(), skin_mesh);
    assert_eq!(parts.len(), 2);
    for (child, _) in &parts {
        assert_gpu_skinned_mesh_intact(app.world(), *child, "re-split subset child");
    }
    let tip_joint = app
        .world()
        .get::<SkinnedMesh>(parts[0].0)
        .expect("re-split skinned")
        .joints[1];
    assert!(
        (app.world()
            .get::<Transform>(tip_joint)
            .expect("tip joint transform")
            .translation
            .y
            - 2.0)
            .abs()
            < 1e-4
    );
}

#[test]
fn non_material_bind_geom_subset_does_not_force_redundant_rebuild_or_disable_deferral() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "MatA" {
    token outputs:surface.connect = </MatA/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.3, 0.7, 0.4)
        token outputs:surface
    }
}
def Mesh "VisibleBox" (prepend apiSchemas = ["MaterialBindingAPI"]) {
    rel material:binding = </MatA>
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    float3[] extent = [(0, 0, 0), (1, 1, 0)]
    def GeomSubset "SelectionSet" {
        uniform token elementType = "face"
        uniform token familyName = "selection"
        int[] indices = [0]
    }
}
def Mesh "HiddenBox" (prepend apiSchemas = ["MaterialBindingAPI"]) {
    rel material:binding = </MatA>
    token visibility = "invisible"
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0)]
    float3[] extent = [(0, 0, 0), (1, 1, 0)]
    def GeomSubset "ModelingSet" {
        uniform token elementType = "face"
        uniform token familyName = "modeling"
        int[] indices = [0]
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .insert_resource(DeferHiddenSourceMeshes)
        .insert_resource(PerformanceCounters {
            enabled: true,
            ..Default::default()
        })
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<ExtendedSkinMaterial>>()
        .init_resource::<Assets<SkinnedMeshInverseBindposes>>();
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

    let visible = find_prim_entity(app.world_mut(), "/VisibleBox");
    let hidden = find_prim_entity(app.world_mut(), "/HiddenBox");
    assert!(subset_children(app.world(), visible).is_empty());
    assert!(app.world().get::<Mesh3d>(visible).is_some());
    assert!(
        app.world().get::<DeferredSourceMesh>(hidden).is_some(),
        "hidden mesh with only non-materialBind GeomSubset should stay deferred"
    );
    assert_eq!(
        app.world()
            .resource::<PerformanceCounters>()
            .animation_read_mesh_calls,
        1,
        "non-materialBind GeomSubset must not trigger redundant parent mesh rebuilds"
    );
}

#[test]
fn duplicate_negative_and_out_of_range_subset_indices_and_face_varying_uv_skinning() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "MatA" {
    token outputs:surface.connect = </MatA/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.85, 0.25, 0.15)
        token outputs:surface
    }
}
def Material "MatB" {
    token outputs:surface.connect = </MatB/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.15, 0.45, 0.9)
        token outputs:surface
    }
}
def SkelRoot "Root" {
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
        rel skel:animationSource = </Root/Anim>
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
    def Mesh "UvSkinMesh" (prepend apiSchemas = ["SkelBindingAPI"]) {
        rel skel:skeleton = </Root/Skel>
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
        texCoord2f[] primvars:st = [(0, 0), (1, 0), (1, 1), (0, 0), (1, 1), (0, 1)] (
            interpolation = "faceVarying"
        )
        int[] primvars:skel:jointIndices = [0, 0, 1, 1] (elementSize = 1, interpolation = "vertex")
        float[] primvars:skel:jointWeights = [1, 1, 1, 1] (elementSize = 1, interpolation = "vertex")
        def GeomSubset "First" (prepend apiSchemas = ["MaterialBindingAPI"]) {
            uniform token elementType = "face"
            uniform token familyName = "materialBind"
            int[] indices = [-3, 0, 0, 99]
            rel material:binding = </MatA>
        }
        def GeomSubset "Second" (prepend apiSchemas = ["MaterialBindingAPI"]) {
            uniform token elementType = "face"
            uniform token familyName = "materialBind"
            int[] indices = [0, 1, 42, -1]
            rel material:binding = </MatB>
        }
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut app = build_app_for_stage(stage);
    let entity = find_prim_entity(app.world_mut(), "/Root/UvSkinMesh");
    let parts = subset_children(app.world(), entity);
    assert_eq!(parts.len(), 2);

    let first = parts
        .iter()
        .find(|(_, p)| p.subset_path.as_deref() == Some("/Root/UvSkinMesh/First"))
        .expect("First part");
    let second = parts
        .iter()
        .find(|(_, p)| p.subset_path.as_deref() == Some("/Root/UvSkinMesh/Second"))
        .expect("Second part");
    assert_eq!(first.1.face_indices.as_ref(), &[0]);
    assert_eq!(second.1.face_indices.as_ref(), &[1]);

    for (child, _) in &parts {
        assert_gpu_skinned_mesh_intact(app.world(), *child, "faceVarying skinned subset child");
        let mesh_handle = &app.world().get::<Mesh3d>(*child).expect("mesh").0;
        let mesh = app
            .world()
            .resource::<Assets<Mesh>>()
            .get(mesh_handle)
            .expect("mesh asset");
        let positions = mesh.count_vertices();
        assert_eq!(positions, 6, "faceVarying mesh expands to 6 face corners");
        assert!(mesh.contains_attribute(Mesh::ATTRIBUTE_UV_0));
        assert_eq!(
            mesh.indices().expect("indices").len(),
            3,
            "each 1-triangle subset emits 3 indices"
        );
    }
}

#[test]
fn standalone_mesh_route_strips_stale_extended_skin_components_on_mesh_replace() {
    let stage = UsdSnippet::new(
        r#"#usda 1.0
def Material "MatA" {
    token outputs:surface.connect = </MatA/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.8, 0.2, 0.2)
        token outputs:surface
    }
}
def Material "MatB" {
    token outputs:surface.connect = </MatB/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.2, 0.2, 0.8)
        token outputs:surface
    }
}
def Mesh "Split" {
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    def GeomSubset "A" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0]
        rel material:binding = </MatA>
    }
    def GeomSubset "B" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [1]
        rel material:binding = </MatB>
    }
}
"#,
    )
    .open_stage()
    .expect("snippet opens");

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<Assets<ExtendedSkinMaterial>>();

    let mesh_path = openusd::sdf::path("/Split").unwrap();
    let entity = world
        .spawn((
            UsdPrimRef::new("/Split"),
            Transform::IDENTITY,
            Visibility::Inherited,
        ))
        .id();
    let ctx = usd_bevy::RouteCtx::new(&stage, &mesh_path);
    usd_bevy::PrimRoute::project(&usd_bevy::route::geom::MeshRoute, &ctx, &mut world, entity);
    usd_bevy::PrimRoute::project(
        &usd_bevy::route::material::MaterialRoute,
        &ctx,
        &mut world,
        entity,
    );

    let parts = subset_children(&world, entity);
    assert_eq!(parts.len(), 2);
    let part_a = parts
        .iter()
        .find(|(_, part)| part.subset_path.as_deref() == Some("/Split/A"))
        .expect("part A")
        .0;
    let source_std = world
        .get::<ProjectedSourceMaterial>(part_a)
        .expect("source standard material")
        .0
        .clone();
    let ext_handle =
        world
            .resource_mut::<Assets<ExtendedSkinMaterial>>()
            .add(ExtendedSkinMaterial {
                base: StandardMaterial::default(),
                extension: usd_bevy::ExtendedSkinExtension::default(),
            });
    world
        .entity_mut(part_a)
        .remove::<MeshMaterial3d<StandardMaterial>>()
        .insert((
            ExtendedSkinMesh,
            MeshMaterial3d(ext_handle),
            SkinnedMesh::default(),
        ));

    // Mutate subset A indices so MeshRoute replaces Mesh3d on reused part_a.
    stage
        .prim(openusd::sdf::path("/Split/A").unwrap())
        .expect("subset A")
        .attribute("indices")
        .set(Value::IntVec(vec![1]))
        .expect("edit A indices");
    stage
        .prim(openusd::sdf::path("/Split/B").unwrap())
        .expect("subset B")
        .attribute("indices")
        .set(Value::IntVec(vec![0]))
        .expect("edit B indices");
    let ctx = usd_bevy::RouteCtx::new(&stage, &mesh_path);
    usd_bevy::PrimRoute::project(&usd_bevy::route::geom::MeshRoute, &ctx, &mut world, entity);

    assert!(
        world.get::<ExtendedSkinMesh>(part_a).is_none()
            && world.get::<SkinnedMesh>(part_a).is_none()
            && world
                .get::<MeshMaterial3d<ExtendedSkinMaterial>>(part_a)
                .is_none(),
        "reused subset part must strip stale GPU skinning components on unskinned Mesh3d replacement"
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(part_a)
            .map(|m| &m.0),
        Some(&source_std),
        "stripping ExtendedSkinMaterial must restore ProjectedSourceMaterial"
    );
}
