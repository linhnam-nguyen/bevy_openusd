use super::*;
use bevy::pbr::MeshMaterial3d;
use bevy::prelude::{AlphaMode, Color};

#[test]
fn runtime_payload_uses_source_independent_of_camera_material() {
    let mut world = World::new();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<Assets<Image>>();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgba(0.2, 0.3, 0.4, 0.8),
            double_sided: true,
            cull_mode: None,
            alpha_mode: AlphaMode::Mask(0.35),
            ..Default::default()
        });
    let display = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(1.0, 0.0, 0.0),
            ..Default::default()
        });
    let entity = world
        .spawn((
            UsdPrimRef::new("/Mesh"),
            ProjectedSourceMaterial(source.clone()),
            MeshMaterial3d(display),
        ))
        .id();
    let paths = ["/Mesh".to_owned()];
    let first = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(first.complete);
    assert_eq!(first.materials.len(), 1);
    let payload: RuntimeMaterialBlob = serde_json::from_slice(&first.materials[0].bytes).unwrap();
    assert_eq!(payload.version, RUNTIME_MATERIAL_VERSION);
    assert_eq!(payload.base_color, [0.2, 0.3, 0.4, 0.8]);
    assert!(payload.double_sided);
    assert_eq!(
        payload.alpha_mode,
        runtime_alpha_mode(AlphaMode::Mask(0.35))
    );
    // Extended clipping/inspection removes the ordinary display binding.
    world
        .entity_mut(entity)
        .remove::<MeshMaterial3d<StandardMaterial>>();
    let second = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(second.complete);
    assert_eq!(second.material_by_entity, first.material_by_entity);
    assert_eq!(second.materials[0].bytes, first.materials[0].bytes);
    // A genuine source change must change the serialized material even while
    // the ordinary camera binding is absent.
    let replacement = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.9, 0.1, 0.2),
            ..Default::default()
        });
    world
        .entity_mut(entity)
        .insert(ProjectedSourceMaterial(replacement));
    let third = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(third.complete);
    assert_ne!(third.material_by_entity, first.material_by_entity);
    let payload: RuntimeMaterialBlob = serde_json::from_slice(&third.materials[0].bytes).unwrap();
    assert_eq!(payload.base_color, [0.9, 0.1, 0.2, 1.0]);
}

#[test]
fn presentation_only_binding_is_not_a_runtime_material_seed() {
    let mut world = World::new();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<Assets<Image>>();
    let display = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    world.spawn((UsdPrimRef::new("/Mesh"), MeshMaterial3d(display)));
    let result = prepare_runtime_payloads_for_paths(&mut world, &["/Mesh".into()]);
    assert!(result.materials.is_empty());
    assert!(result.material_by_entity.is_empty());
}

#[test]
fn missing_known_authored_source_marks_payload_incomplete() {
    use bevy::mesh::Mesh;
    use usd_bevy::route::{
        PrimRoute, RouteCtx,
        geom::MeshRoute,
        material::{MaterialRoute, UsdMaterialCache},
    };
    let stage = usd_bevy::UsdSnippet::new(
        r#"#usda 1.0
    def Material "Steel" {
        token outputs:surface.connect = </Steel/Shader.outputs:surface>
        def Shader "Shader" {
            uniform token info:id = "UsdPreviewSurface"
            color3f inputs:diffuseColor = (0.25, 0.3, 0.4)
            token outputs:surface
        }
    }
    def Mesh "Triangle" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        rel material:binding = </Steel>
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    }
    def Mesh "Unbound" {
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    }
    "#,
    )
    .open_stage()
    .unwrap();
    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<UsdMaterialCache>();
    let paths = ["/Triangle".to_owned(), "/Unbound".to_owned()];
    let entities: Vec<_> = paths
        .iter()
        .map(|name| {
            let path = openusd::sdf::path(name).unwrap();
            let ctx = RouteCtx::new(&stage, &path);
            let entity = world.spawn(UsdPrimRef::new(name.as_str())).id();
            MeshRoute.project(&ctx, &mut world, entity);
            MaterialRoute.project(&ctx, &mut world, entity);
            entity
        })
        .collect();
    let before = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(before.complete);
    assert!(before.material_by_entity.contains_key("/Triangle"));
    assert!(!before.material_by_entity.contains_key("/Unbound"));
    world
        .entity_mut(entities[0])
        .remove::<ProjectedSourceMaterial>();
    let after = prepare_runtime_payloads_for_paths(&mut world, &paths);
    assert!(!after.complete);
    assert!(after.material_by_entity.is_empty());
}

#[test]
fn single_subset_opacity_and_packed_mr_roundtrips_through_runtime_payload() {
    use bevy::mesh::Mesh;
    use usd_bevy::route::{
        PrimRoute, RouteCtx,
        geom::MeshRoute,
        material::{MaterialRoute, UsdMaterialCache, UsdTextureCache},
    };

    let dir = tempfile::tempdir().unwrap();
    let diffuse_path = dir.path().join("wing_rgba.png");
    let rough_path = dir.path().join("rough.png");
    let metal_path = dir.path().join("metal.png");
    image::save_buffer(
        &diffuse_path,
        &[
            180, 90, 40, 110, 180, 90, 40, 110, 180, 90, 40, 110, 180, 90, 40, 110,
        ],
        2,
        2,
        image::ColorType::Rgba8,
    )
    .unwrap();
    image::save_buffer(
        &rough_path,
        &[
            70, 70, 70, 255, 70, 70, 70, 255, 70, 70, 70, 255, 70, 70, 70, 255,
        ],
        2,
        2,
        image::ColorType::Rgba8,
    )
    .unwrap();
    image::save_buffer(
        &metal_path,
        &[
            210, 210, 210, 255, 210, 210, 210, 255, 210, 210, 210, 255, 210, 210, 210, 255,
        ],
        2,
        2,
        image::ColorType::Rgba8,
    )
    .unwrap();
    let diff = diffuse_path.to_string_lossy().replace('\\', "/");
    let rough = rough_path.to_string_lossy().replace('\\', "/");
    let metal = metal_path.to_string_lossy().replace('\\', "/");

    let stage = usd_bevy::UsdSnippet::new(&format!(
        r#"#usda 1.0
def Material "WingMat" {{
    token outputs:surface.connect = </WingMat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor.connect = </WingMat/Color.outputs:rgb>
        float inputs:opacity.connect = </WingMat/Color.outputs:a>
        float inputs:roughness.connect = </WingMat/R.outputs:r>
        float inputs:metallic.connect = </WingMat/M.outputs:r>
        token outputs:surface
    }}
    def Shader "Color" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{diff}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float3 outputs:rgb
        float outputs:a
    }}
    def Shader "R" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{rough}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float outputs:r
    }}
    def Shader "M" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{metal}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float outputs:r
    }}
}}
def Mesh "Wing" {{
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    def GeomSubset "WingFaces" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0]
        rel material:binding = </WingMat>
    }}
}}
"#
    ))
    .open_stage()
    .unwrap();

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<UsdMaterialCache>();
    world.init_resource::<UsdTextureCache>();

    let wing_path = openusd::sdf::path("/Wing").unwrap();
    let ctx = RouteCtx::new(&stage, &wing_path);
    let entity = world.spawn(UsdPrimRef::new("/Wing")).id();
    MeshRoute.project(&ctx, &mut world, entity);
    MaterialRoute.project(&ctx, &mut world, entity);

    let prepared = prepare_runtime_payloads_for_paths(&mut world, &["/Wing".to_owned()]);
    assert!(prepared.complete);
    assert!(prepared.material_by_entity.contains_key("/Wing"));
    let mat_blob: RuntimeMaterialBlob =
        serde_json::from_slice(&prepared.materials[0].bytes).unwrap();
    assert_eq!(mat_blob.alpha_mode, RuntimeAlphaMode::Blend);
    assert_eq!(mat_blob.perceptual_roughness, 1.0);
    assert_eq!(mat_blob.metallic, 1.0);

    let base_id = mat_blob.textures.base_color.as_deref().unwrap();
    let base_tex = prepared
        .textures
        .iter()
        .find(|t| t.blob_id.0 == base_id)
        .unwrap();
    let base_img = RuntimeTexturePayload::decode(&base_tex.bytes)
        .unwrap()
        .into_image(None)
        .unwrap();
    assert_eq!(
        base_img.texture_descriptor.format,
        bevy::render::render_resource::TextureFormat::Rgba8UnormSrgb
    );
    assert_eq!(&base_img.data.as_ref().unwrap()[..4], &[180, 90, 40, 110]);

    let mr_id = mat_blob.textures.metallic_roughness.as_deref().unwrap();
    let mr_tex = prepared
        .textures
        .iter()
        .find(|t| t.blob_id.0 == mr_id)
        .unwrap();
    let mr_img = RuntimeTexturePayload::decode(&mr_tex.bytes)
        .unwrap()
        .into_image(None)
        .unwrap();
    assert_eq!(
        mr_img.texture_descriptor.format,
        bevy::render::render_resource::TextureFormat::Rgba8Unorm
    );
    assert_eq!(&mr_img.data.as_ref().unwrap()[..4], &[255, 70, 210, 255]);
}

#[test]
fn multi_subset_split_mesh_does_not_mark_runtime_payload_incomplete() {
    use bevy::mesh::Mesh;
    use usd_bevy::route::{
        PrimRoute, RouteCtx,
        geom::MeshRoute,
        material::{MaterialRoute, UsdMaterialCache},
    };

    let stage = usd_bevy::UsdSnippet::new(
        r#"#usda 1.0
def Material "Red" {
    token outputs:surface.connect = </Red/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.9, 0.1, 0.1)
        token outputs:surface
    }
}
def Material "Blue" {
    token outputs:surface.connect = </Blue/Shader.outputs:surface>
    def Shader "Shader" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.1, 0.2, 0.9)
        token outputs:surface
    }
}
def Mesh "Split" {
    int[] faceVertexCounts = [3, 3]
    int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    def GeomSubset "S1" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [0]
        rel material:binding = </Red>
    }
    def GeomSubset "S2" (prepend apiSchemas = ["MaterialBindingAPI"]) {
        uniform token elementType = "face"
        uniform token familyName = "materialBind"
        int[] indices = [1]
        rel material:binding = </Blue>
    }
}
def Mesh "Plain" (prepend apiSchemas = ["MaterialBindingAPI"]) {
    rel material:binding = </Red>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}
"#,
    )
    .open_stage()
    .unwrap();

    let mut world = World::new();
    world.init_resource::<Assets<Mesh>>();
    world.init_resource::<Assets<StandardMaterial>>();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<UsdMaterialCache>();

    for name in ["/Split", "/Plain"] {
        let path = openusd::sdf::path(name).unwrap();
        let ctx = RouteCtx::new(&stage, &path);
        let entity = world.spawn(UsdPrimRef::new(name)).id();
        MeshRoute.project(&ctx, &mut world, entity);
        MaterialRoute.project(&ctx, &mut world, entity);
    }

    let prepared =
        prepare_runtime_payloads_for_paths(&mut world, &["/Split".to_owned(), "/Plain".to_owned()]);
    assert!(
        prepared.complete,
        "split multi-subset mesh must not cause missing_source incompleteness"
    );
    assert!(prepared.material_by_entity.contains_key("/Plain"));
    assert!(!prepared.material_by_entity.contains_key("/Split"));
}
