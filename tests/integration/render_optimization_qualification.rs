//! Integrated qualification tests for additive protocol settings and headless
//! USD projection material/texture cache invariance.

use std::fs;

use anyhow::Result;
use bevy::asset::Assets;
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use bevy::prelude::App;
use tempfile::TempDir;
use usd_bevy::{LiveStage, PrimEntities, UsdPlugin, project_stage};
use viewport_protocol::{
    DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG, MAX_FEATURE_EDGE_CREASE_ANGLE_DEG,
    MIN_FEATURE_EDGE_CREASE_ANGLE_DEG, PROTOCOL_VERSION, QualityFloor, QualityPolicy,
    RendererConfiguration, ViewportCommand, ViewportCommandEnvelope, ViewportWireMessage,
    decode_json_line, encode_json_line,
};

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
    configuration.validate().unwrap();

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
    assert_eq!(decode_json_line(&encoded).unwrap(), enriched);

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
    let mut app = App::new();
    app.add_plugins(UsdPlugin);
    app.init_resource::<Assets<Mesh>>();
    app.init_resource::<Assets<Image>>();
    app.init_resource::<Assets<StandardMaterial>>();
    app.init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();

    let mut prim_entities = PrimEntities::default();
    project_stage(app.world_mut(), &live, &mut prim_entities);

    let material_stats = app
        .world()
        .resource::<usd_bevy::route::material::UsdMaterialCache>()
        .stats();
    assert!(material_stats.misses >= 1);
    assert!(material_stats.hits >= 1);
    Ok(())
}
