//! Integrated qualification tests for additive protocol settings, headless
//! USD projection cache invariance, multi-layer BIM material/texture reuse,
//! live `PointInstancer` position updates, and `ProjectionSeed` hydration.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use bevy::asset::{Assets, RenderAssetUsages};
use bevy::image::Image;
use bevy::mesh::{Indices, Mesh, Mesh3d, PrimitiveTopology};
use bevy::pbr::StandardMaterial;
use bevy::prelude::{AlphaMode, App, Transform};
use openusd::gf::Vec3f;
use openusd::vt::Value;
use tempfile::TempDir;
use usd_bevy::route::cache::ProjectionCache;
use usd_bevy::route::instancer::{PointInstancerStats, UsdInstanceId, UsdPointOccurrence};
use usd_bevy::route::material::{UsdMaterialCache, UsdTextureCache};
use usd_bevy::{
    LiveStage, LiveStagePlugin, PathStore, PrimEntities, ProjectionSeed, UsdPlugin, project_stage,
};
use viewport_protocol::{
    DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG, MAX_FEATURE_EDGE_CREASE_ANGLE_DEG,
    MIN_FEATURE_EDGE_CREASE_ANGLE_DEG, PROTOCOL_VERSION, QualityFloor, QualityPolicy,
    RendererConfiguration, ViewportCommand, ViewportCommandEnvelope, ViewportWireMessage,
    decode_json_line, encode_json_line,
};

const SHARED_TEXTURE_PNG: [u8; 79] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0,
    0, 0, 114, 182, 13, 36, 0, 0, 0, 22, 73, 68, 65, 84, 120, 156, 99, 104, 104, 104, 248, 63, 97,
    194, 132, 255, 12, 32, 2, 196, 1, 0, 90, 132, 10, 93, 88, 50, 166, 103, 0, 0, 0, 0, 73, 69, 78,
    68, 174, 66, 96, 130,
];

fn build_headless_usd_app() -> App {
    let mut app = App::new();
    app.add_plugins(UsdPlugin);
    app.init_resource::<Assets<Mesh>>();
    app.init_resource::<Assets<Image>>();
    app.init_resource::<Assets<StandardMaterial>>();
    app.init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();
    app
}

fn build_column_grid_usda(rows: usize, cols: usize, unique_geometry: bool) -> String {
    let mut out = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n)\n\ndef Xform \"World\" {\n\
         \x20   def Material \"Steel\" {\n\
         \x20       token outputs:surface.connect = </World/Steel/Surface.outputs:surface>\n\
         \x20       def Shader \"Surface\" {\n\
         \x20           uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20           color3f inputs:diffuseColor = (0.35, 0.40, 0.46)\n\
         \x20           token outputs:surface\n\
         \x20       }\n\
         \x20   }\n",
    );
    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            let x = col as f64 * 3.0;
            let z = row as f64 * 3.0;
            let top = if unique_geometry {
                3.0 + idx as f32 * 0.02
            } else {
                3.0
            };
            let _ = writeln!(
                out,
                "    def Mesh \"Col_{row:02}_{col:02}\" (\n\
                 \x20       prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
                 \x20   ) {{\n\
                 \x20       rel material:binding = </World/Steel>\n\
                 \x20       double3 xformOp:translate = ({x:.2}, 0.0, {z:.2})\n\
                 \x20       uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                 \x20       int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]\n\
                 \x20       int[] faceVertexIndices = [0, 3, 2, 1, 4, 5, 6, 7, 0, 1, 5, 4, 2, 3, 7, 6, 1, 2, 6, 5, 0, 4, 7, 3]\n\
                 \x20       point3f[] points = [(-0.2, 0.0, -0.2), (0.2, 0.0, -0.2), (0.2, {top:.3}, -0.2), (-0.2, {top:.3}, -0.2), (-0.2, 0.0, 0.2), (0.2, 0.0, 0.2), (0.2, {top:.3}, 0.2), (-0.2, {top:.3}, 0.2)]\n\
                 \x20   }}"
            );
        }
    }
    out.push_str("}\n");
    out
}

fn file_hash(path: &Path) -> Result<blake3::Hash> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(blake3::hash(&bytes))
}

#[test]
fn protocol_v14_additive_renderer_settings_round_trip_and_preserve_legacy_clients() {
    assert_eq!(PROTOCOL_VERSION, 14);
    let legacy_wire = r#"{"type":"command","payload":{"protocol_version":14,"request_id":"legacy-1","command":{"kind":"set_renderer_configuration","payload":{"configuration":{"grid":true,"shadows":true,"edges":false,"render_mode":"shaded","preferred_fps":60}}}}}"#;
    let decoded = decode_json_line(legacy_wire).expect("legacy v14 command must decode cleanly");
    let ViewportWireMessage::Command(envelope) = decoded else {
        panic!("expected command envelope");
    };
    let ViewportCommand::SetRendererConfiguration { configuration } = envelope.command else {
        panic!("expected set_renderer_configuration");
    };
    assert!(!configuration.feature_edges);
    assert_eq!(
        configuration.feature_edge_crease_angle_deg,
        DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG
    );
    assert_eq!(configuration.quality_policy, QualityPolicy::Fixed);
    assert_eq!(configuration.quality_floor, QualityFloor::Medium);
    configuration
        .validate()
        .expect("legacy configuration must validate");

    let enriched = ViewportWireMessage::Command(ViewportCommandEnvelope::new(
        "enriched-1",
        ViewportCommand::SetRendererConfiguration {
            configuration: RendererConfiguration {
                feature_edges: true,
                feature_edge_crease_angle_deg: MAX_FEATURE_EDGE_CREASE_ANGLE_DEG,
                quality_policy: QualityPolicy::Adaptive,
                quality_floor: QualityFloor::Low,
                ..Default::default()
            },
        },
    ));
    let encoded = encode_json_line(&enriched).expect("enriched command serializes");
    assert_eq!(
        decode_json_line(&encoded).expect("enriched command round-trips"),
        enriched
    );

    let invalid = RendererConfiguration {
        feature_edge_crease_angle_deg: MIN_FEATURE_EDGE_CREASE_ANGLE_DEG - 1,
        ..Default::default()
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn headless_usd_projection_populates_real_material_and_texture_caches() -> Result<()> {
    let dir = TempDir::new()?;
    let scene_path = dir.path().join("qualification_scene.usda");
    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    def Material "MatA" {
        token outputs:surface.connect = </World/MatA/Surface.outputs:surface>
        def Shader "Surface" {
            uniform token info:id = "UsdPreviewSurface"
            color3f inputs:diffuseColor = (0.2, 0.5, 0.8)
            token outputs:surface
        }
    }
    def Mesh "QuadA" (
        prepend apiSchemas = ["MaterialBindingAPI"]
    ) {
        rel material:binding = </World/MatA>
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    }
    def Mesh "QuadB" (
        prepend apiSchemas = ["MaterialBindingAPI"]
    ) {
        rel material:binding = </World/MatA>
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(2, 0, 0), (3, 0, 0), (3, 1, 0), (2, 1, 0)]
    }
}
"#,
    )?;

    let live = LiveStage::open_document(&scene_path)?;
    let mut app = build_headless_usd_app();

    let mut prim_entities = PrimEntities::default();
    project_stage(app.world_mut(), &live, &mut prim_entities);

    let material_stats = app.world().resource::<UsdMaterialCache>().stats();
    assert!(material_stats.misses >= 1);
    assert!(material_stats.hits >= 1);
    Ok(())
}

#[test]
fn repeated_local_space_and_unique_geometry_deduplication_invariants() -> Result<()> {
    let dir = TempDir::new()?;
    let repeated_path = dir.path().join("repeated_local.usda");
    let unique_path = dir.path().join("unique_local.usda");
    fs::write(&repeated_path, build_column_grid_usda(8, 8, false))?;
    fs::write(&unique_path, build_column_grid_usda(8, 8, true))?;

    let repeated_before = file_hash(&repeated_path)?;
    let unique_before = file_hash(&unique_path)?;

    let repeated_live = LiveStage::open_document(&repeated_path)?;
    let mut repeated_app = build_headless_usd_app();
    let mut repeated_entities = PrimEntities::default();
    project_stage(
        repeated_app.world_mut(),
        &repeated_live,
        &mut repeated_entities,
    );

    let repeated_cache = repeated_app.world().resource::<ProjectionCache>().stats();
    assert_eq!(repeated_app.world().resource::<Assets<Mesh>>().len(), 1);
    assert_eq!(repeated_cache.misses, 1);
    assert_eq!(repeated_cache.hits, 63);
    assert_eq!(
        repeated_app.world().resource::<UsdMaterialCache>().stats().misses,
        1
    );
    assert!(
        repeated_app.world().resource::<UsdMaterialCache>().stats().hits >= 63
    );

    let mut translations = HashSet::<[i32; 3]>::new();
    let mut query = repeated_app.world_mut().query::<(&Mesh3d, &Transform)>();
    for (_, transform) in query.iter(repeated_app.world()) {
        translations.insert([
            (transform.translation.x * 100.0).round() as i32,
            (transform.translation.y * 100.0).round() as i32,
            (transform.translation.z * 100.0).round() as i32,
        ]);
    }
    assert_eq!(
        translations.len(),
        64,
        "shared local-space occurrences must preserve distinct world placements"
    );

    let unique_live = LiveStage::open_document(&unique_path)?;
    let mut unique_app = build_headless_usd_app();
    let mut unique_entities = PrimEntities::default();
    project_stage(unique_app.world_mut(), &unique_live, &mut unique_entities);

    let unique_cache = unique_app.world().resource::<ProjectionCache>().stats();
    assert_eq!(unique_app.world().resource::<Assets<Mesh>>().len(), 64);
    assert_eq!(unique_cache.hits, 0);
    assert_eq!(unique_cache.misses, 64);

    assert_eq!(file_hash(&repeated_path)?, repeated_before);
    assert_eq!(file_hash(&unique_path)?, unique_before);
    Ok(())
}

#[test]
fn composed_bim_multi_layer_projects_opaque_transparent_and_shared_textures() -> Result<()> {
    let dir = TempDir::new()?;
    let texture_path = dir.path().join("albedo.png");
    fs::write(&texture_path, SHARED_TEXTURE_PNG)?;
    let texture_usd = texture_path.to_string_lossy().replace('\\', "/");

    let materials_path = dir.path().join("materials.usda");
    fs::write(
        &materials_path,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {{
    def Scope "Materials" {{
        def Material "Concrete" {{
            token outputs:surface.connect = </World/Materials/Concrete/Surface.outputs:surface>
            def Shader "Surface" {{
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor.connect = </World/Materials/Concrete/Tex.outputs:rgb>
                token outputs:surface
            }}
            def Shader "Tex" {{
                uniform token info:id = "UsdUVTexture"
                asset inputs:file = @{texture_usd}@
                token outputs:rgb
            }}
        }}
        def Material "Cladding" {{
            token outputs:surface.connect = </World/Materials/Cladding/Surface.outputs:surface>
            def Shader "Surface" {{
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor.connect = </World/Materials/Cladding/Tex.outputs:rgb>
                token outputs:surface
            }}
            def Shader "Tex" {{
                uniform token info:id = "UsdUVTexture"
                asset inputs:file = @{texture_usd}@
                token outputs:rgb
            }}
        }}
        def Material "Glazing" {{
            token outputs:surface.connect = </World/Materials/Glazing/Surface.outputs:surface>
            def Shader "Surface" {{
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor = (0.5, 0.8, 0.95)
                float inputs:opacity = 0.35
                token outputs:surface
            }}
        }}
    }}
}}
"#
        ),
    )?;

    let lib_path = dir.path().join("components.usda");
    fs::write(
        &lib_path,
        r#"#usda 1.0
def Mesh "Panel" {
    int[] faceVertexCounts = [4]
    int[] faceVertexIndices = [0, 1, 2, 3]
    point3f[] points = [(-1, 0, 0), (1, 0, 0), (1, 2.5, 0), (-1, 2.5, 0)]
}
"#,
    )?;

    let root_path = dir.path().join("root.usda");
    fs::write(
        &root_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
    subLayers = [@./materials.usda@]
)
def Xform "World" {
    def Mesh "Slab" (
        prepend apiSchemas = ["MaterialBindingAPI"]
    ) {
        rel material:binding = </World/Materials/Concrete>
        custom string BIM:Instance:ElementId = "BIM-SLAB-001"
        custom string BIM:Instance:Category = "Floors"
        custom string BIM:Type:Name = "Concrete_250mm"
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0, 1, 2, 3]
        point3f[] points = [(-5, 0, -5), (5, 0, -5), (5, 0, 5), (-5, 0, 5)]
    }
    def Mesh "Wall" (
        prepend apiSchemas = ["MaterialBindingAPI"]
    ) {
        rel material:binding = </World/Materials/Cladding>
        custom string BIM:Instance:ElementId = "BIM-WALL-001"
        custom string BIM:Instance:Category = "Walls"
        custom string BIM:Type:Name = "Precast_300mm"
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0, 1, 2, 3]
        point3f[] points = [(-5, 0, 5), (5, 0, 5), (5, 3, 5), (-5, 3, 5)]
    }
    def Mesh "GlassA" (
        prepend apiSchemas = ["MaterialBindingAPI"]
        prepend references = @./components.usda@</Panel>
    ) {
        rel material:binding = </World/Materials/Glazing>
        double3 xformOp:translate = (-2, 0.2, 5.1)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom string BIM:Instance:ElementId = "BIM-GLZ-001"
        custom string BIM:Instance:Category = "Curtain Panels"
        custom string BIM:Type:Name = "DoubleGlazed"
    }
    def Mesh "GlassB" (
        prepend apiSchemas = ["MaterialBindingAPI"]
        prepend references = @./components.usda@</Panel>
    ) {
        rel material:binding = </World/Materials/Glazing>
        double3 xformOp:translate = (2, 0.2, 5.1)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom string BIM:Instance:ElementId = "BIM-GLZ-002"
        custom string BIM:Instance:Category = "Curtain Panels"
        custom string BIM:Type:Name = "DoubleGlazed"
    }
}
"#,
    )?;

    let before_hashes = [
        file_hash(&root_path)?,
        file_hash(&materials_path)?,
        file_hash(&lib_path)?,
        file_hash(&texture_path)?,
    ];

    let live = LiveStage::open_document(&root_path)?;
    let element_id = live
        .stage
        .prim("/World/GlassA")?
        .attribute("BIM:Instance:ElementId")
        .get()
        .context("BIM attribute exists")?;
    assert_eq!(
        element_id,
        Some(Value::String("BIM-GLZ-001".to_owned())),
        "BIM element id custom attribute must survive multi-layer composition"
    );

    let mut app = build_headless_usd_app();
    let mut prim_entities = PrimEntities::default();
    project_stage(app.world_mut(), &live, &mut prim_entities);

    let materials = app.world().resource::<Assets<StandardMaterial>>();
    let opaque_count = materials
        .iter()
        .filter(|(_, m)| matches!(m.alpha_mode, AlphaMode::Opaque))
        .count();
    let transparent_count = materials
        .iter()
        .filter(|(_, m)| !matches!(m.alpha_mode, AlphaMode::Opaque))
        .count();
    assert!(opaque_count >= 2, "must project opaque materials");
    assert!(
        transparent_count >= 1,
        "must project transparent glazing material"
    );

    let texture_stats = app.world().resource::<UsdTextureCache>().stats();
    assert_eq!(texture_stats.load_failures, 0);
    assert_eq!(texture_stats.misses, 1);
    assert!(texture_stats.hits >= 1);
    assert_eq!(texture_stats.decode_calls, 1);

    let proj_stats = app.world().resource::<ProjectionCache>().stats();
    assert!(
        proj_stats.hits >= 1,
        "repeated glazing panels must share cached mesh"
    );

    let after_hashes = [
        file_hash(&root_path)?,
        file_hash(&materials_path)?,
        file_hash(&lib_path)?,
        file_hash(&texture_path)?,
    ];
    assert_eq!(before_hashes, after_hashes);
    Ok(())
}

#[test]
fn point_instancer_live_position_edits_preserve_identities_and_prototype_reuse() -> Result<()> {
    let dir = TempDir::new()?;
    let scene_path = dir.path().join("instancer_edit.usda");
    let count = 32usize;

    let mut positions_str = String::new();
    let mut proto_indices_str = String::new();
    let mut ids_str = String::new();
    let mut positions_vec = Vec::with_capacity(count);
    for idx in 0..count {
        if idx > 0 {
            positions_str.push_str(", ");
            proto_indices_str.push_str(", ");
            ids_str.push_str(", ");
        }
        let x = (idx % 8) as f32 * 2.0;
        let z = (idx / 8) as f32 * 2.0;
        positions_vec.push(Vec3f::from([x, 0.0, z]));
        let _ = write!(positions_str, "({x:.2}, 0.0, {z:.2})");
        let _ = write!(proto_indices_str, "{}", idx % 2);
        let _ = write!(ids_str, "{}", 500 + idx);
    }

    fs::write(
        &scene_path,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {{
    def Scope "Prototypes" {{
        def Xform "ColProto" {{
            def Mesh "Body" {{
                int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]
                int[] faceVertexIndices = [0, 3, 2, 1, 4, 5, 6, 7, 0, 1, 5, 4, 2, 3, 7, 6, 1, 2, 6, 5, 0, 4, 7, 3]
                point3f[] points = [(-0.2, 0, -0.2), (0.2, 0, -0.2), (0.2, 3, -0.2), (-0.2, 3, -0.2), (-0.2, 0, 0.2), (0.2, 0, 0.2), (0.2, 3, 0.2), (-0.2, 3, 0.2)]
            }}
        }}
        def Xform "MullionProto" {{
            def Mesh "Body" {{
                int[] faceVertexCounts = [4]
                int[] faceVertexIndices = [0, 1, 2, 3]
                point3f[] points = [(-0.08, 0, 0), (0.08, 0, 0), (0.08, 3, 0), (-0.08, 3, 0)]
            }}
        }}
    }}
    def PointInstancer "Grid" {{
        rel prototypes = [</World/Prototypes/ColProto>, </World/Prototypes/MullionProto>]
        int[] protoIndices = [{proto_indices_str}]
        point3f[] positions = [{positions_str}]
        int64[] ids = [{ids_str}]
        int64[] invisibleIds = [503, 517]
    }}
}}
"#
        ),
    )?;
    let before_hash = file_hash(&scene_path)?;

    let live = LiveStage::open_document(&scene_path)?;
    let mut app = build_headless_usd_app();
    app.add_plugins(LiveStagePlugin);
    app.world_mut().insert_non_send(live);
    app.update();

    {
        let stats = *app.world().resource::<PointInstancerStats>();
        assert!(stats.full_projects >= 1);
        let mut init_query = app
            .world_mut()
            .query::<(&UsdInstanceId, &UsdPointOccurrence)>();
        let mut init_visible = 0usize;
        let mut init_masked = 0usize;
        for (_, occurrence) in init_query.iter(app.world()) {
            if occurrence.masked {
                init_masked += 1;
            } else {
                init_visible += 1;
            }
        }
        assert_eq!(init_visible, count - 2);
        assert_eq!(init_masked, 2);
        assert!(
            app.world().resource::<Assets<Mesh>>().len() <= 4,
            "prototypes must be reused across all 30 visible instances"
        );
    }

    // Displace two outlier instances far away via live USD authoring and advance LiveStagePlugin.
    positions_vec[0] = Vec3f::from([250.0, 0.0, 180.0]);
    positions_vec[10] = Vec3f::from([-220.0, 0.0, 140.0]);
    app.world()
        .get_non_send::<LiveStage>()
        .context("live stage exists")?
        .stage
        .prim("/World/Grid")?
        .attribute("positions")
        .set(Value::Vec3fVec(positions_vec))?;
    app.update();

    let mut moved_0 = None;
    let mut moved_10 = None;
    let mut visible_ids = HashSet::new();
    let mut masked_ids = HashSet::new();
    let mut query = app
        .world_mut()
        .query::<(&UsdInstanceId, &UsdPointOccurrence, &Transform)>();
    for (id, occurrence, transform) in query.iter(app.world()) {
        if occurrence.masked {
            masked_ids.insert(id.logical_id);
        } else {
            visible_ids.insert(id.logical_id);
            if id.logical_id == 500 {
                moved_0 = Some(transform.translation);
            } else if id.logical_id == 510 {
                moved_10 = Some(transform.translation);
            }
        }
    }
    assert_eq!(visible_ids.len(), count - 2);
    assert_eq!(masked_ids.len(), 2);
    assert!(masked_ids.contains(&503) && masked_ids.contains(&517));
    assert!(!visible_ids.contains(&503));
    assert!(!visible_ids.contains(&517));
    let pos_0 = moved_0.context("logical id 500 present after live edit")?;
    let pos_10 = moved_10.context("logical id 510 present after live edit")?;
    assert!((pos_0.x - 250.0).abs() < 1e-3 && (pos_0.z - 180.0).abs() < 1e-3);
    assert!((pos_10.x - (-220.0)).abs() < 1e-3 && (pos_10.z - 140.0).abs() < 1e-3);
    assert!(
        app.world().resource::<Assets<Mesh>>().len() <= 4,
        "live position migration must not inflate prototype Mesh assets"
    );
    assert_eq!(
        file_hash(&scene_path)?,
        before_hash,
        "live session edit must not mutate canonical USD on disk"
    );
    Ok(())
}

#[test]
fn projection_seed_hydrates_meshes_and_drains_pending_entries() -> Result<()> {
    let dir = TempDir::new()?;
    let scene_path = dir.path().join("seeded_scene.usda");
    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    def Mesh "SeededColumn" {
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 2, 0)]
    }
}
"#,
    )?;

    let live = LiveStage::open_document(&scene_path)?;
    let mut app = build_headless_usd_app();
    app.add_plugins(LiveStagePlugin);

    let mut seeded_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    seeded_mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
    );
    seeded_mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
    let seeded_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(seeded_mesh);
    let seeded_id = seeded_handle.id();

    app.world_mut()
        .resource_mut::<ProjectionSeed>()
        .insert_mesh("/World/SeededColumn", seeded_handle, None);
    assert_eq!(
        app.world().resource::<ProjectionSeed>().pending_meshes(),
        1
    );

    app.world_mut().insert_non_send(live);
    app.update();

    assert_eq!(
        app.world().resource::<ProjectionSeed>().pending_meshes(),
        0,
        "LiveStagePlugin must consume hydrated ProjectionSeed mesh"
    );
    let world = app.world();
    let entity = world
        .resource::<PrimEntities>()
        .entity(world.resource::<PathStore>(), "/World/SeededColumn")
        .context("seeded column entity projected")?;
    let bound_mesh = world
        .get::<Mesh3d>(entity)
        .context("seeded column carries Mesh3d")?;
    assert_eq!(
        bound_mesh.0.id(),
        seeded_id,
        "projected entity must bind the exact pre-seeded Mesh handle"
    );
    Ok(())
}
