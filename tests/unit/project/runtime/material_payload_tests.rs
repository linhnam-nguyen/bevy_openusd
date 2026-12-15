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
