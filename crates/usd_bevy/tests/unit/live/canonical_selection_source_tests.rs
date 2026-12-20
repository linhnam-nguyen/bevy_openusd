use super::{CanonicalSourceRevision, CanonicalStaticMeshInput, LiveStage};
use bevy::prelude::Vec3;

const SOURCE: &str = r#"#usda 1.0
def Xform "Parent" {
    double3 xformOp:translate = (10, 2, 0)
    uniform token[] xformOpOrder = ["xformOp:translate"]
    def Mesh "Leaf" {
        uniform token subdivisionScheme = "none"
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
    }
}
"#;

#[test]
fn canonical_static_read_does_not_require_a_render_entity() -> anyhow::Result<()> {
    let stage = crate::UsdSnippet::new(SOURCE).open_stage()?;
    let live = LiveStage::new(stage);
    let revision = CanonicalSourceRevision::capture(&live).expect("settled canonical source");
    let source = CanonicalStaticMeshInput::capture(&live, revision, "/Parent/Leaf", 100_000)
        .expect("canonical mesh without ECS projection");
    assert_eq!(
        source.local_bounds(),
        (Vec3::ZERO, Vec3::new(1.0, 1.0, 0.0))
    );
    assert_eq!(
        source.world_from_local().transform_point3(Vec3::ZERO),
        Vec3::new(10.0, 2.0, 0.0)
    );
    assert!(source.prepare(&live).is_some());
    Ok(())
}

#[test]
fn canonical_input_cannot_be_reused_after_stage_replacement() -> anyhow::Result<()> {
    let stage = crate::UsdSnippet::new(SOURCE).open_stage()?;
    let mut live = LiveStage::new(stage);
    let revision = CanonicalSourceRevision::capture(&live).expect("settled canonical source");
    let input = CanonicalStaticMeshInput::capture(&live, revision, "/Parent/Leaf", 100_000)
        .expect("canonical mesh without ECS projection");
    live.replace_stage(crate::UsdSnippet::new(SOURCE).open_stage()?);
    assert!(input.prepare(&live).is_none());
    assert!(CanonicalStaticMeshInput::capture(&live, revision, "/Parent/Leaf", 100_000).is_none());
    Ok(())
}

#[test]
fn canonical_cube_uses_the_render_shape_route_without_ecs() -> anyhow::Result<()> {
    let stage = crate::UsdSnippet::new(
        r#"#usda 1.0
    def Cube "Box" { double size = 4 }
    "#,
    )
    .open_stage()?;
    let live = LiveStage::new(stage);
    let revision = CanonicalSourceRevision::capture(&live).expect("canonical revision");
    let source = CanonicalStaticMeshInput::capture(&live, revision, "/Box", 100_000)
        .expect("qualified built-in procedural shape");
    assert_eq!(source.local_bounds(), (Vec3::splat(-2.0), Vec3::splat(2.0)));
    assert!(source.source_work() > 0);
    assert!(source.prepare(&live).is_some());
    assert!(CanonicalStaticMeshInput::capture(&live, revision, "/Box", 1).is_none());
    Ok(())
}

#[test]
fn invalid_shape_and_insufficient_mesh_budget_are_rejected() -> anyhow::Result<()> {
    let live = LiveStage::new(crate::UsdSnippet::new(SOURCE).open_stage()?);
    let revision = CanonicalSourceRevision::capture(&live).expect("canonical revision");
    assert!(CanonicalStaticMeshInput::capture(&live, revision, "/Parent/Leaf", 1).is_none());
    let live = LiveStage::new(
        crate::UsdSnippet::new(
            r#"#usda 1.0
    def Cube "Box" { double size = -4 }
    "#,
        )
        .open_stage()?,
    );
    let revision = CanonicalSourceRevision::capture(&live).expect("canonical revision");
    assert!(CanonicalStaticMeshInput::capture(&live, revision, "/Box", 100_000).is_none());
    Ok(())
}

#[test]
fn malformed_authored_topology_is_not_repaired_for_exact_selection() -> anyhow::Result<()> {
    for input in [
        SOURCE.replace("[0, 1, 2]", "[0, 1, 99]"),
        SOURCE.replace("[0, 1, 2]", "[0, 1, -1]"),
        SOURCE.replace("faceVertexCounts = [3]", "faceVertexCounts = [4]"),
    ] {
        let live = LiveStage::new(crate::UsdSnippet::new(input.as_str()).open_stage()?);
        let revision = CanonicalSourceRevision::capture(&live).expect("canonical revision");
        assert!(
            CanonicalStaticMeshInput::capture(&live, revision, "/Parent/Leaf", 100_000).is_none()
        );
    }
    Ok(())
}

#[test]
fn animated_transform_requires_explicit_time_and_rejects_stale_pose() -> anyhow::Result<()> {
    let source = SOURCE.replace(
        "double3 xformOp:translate = (10, 2, 0)",
        "double3 xformOp:translate.timeSamples = { 0: (10, 2, 0), 10: (20, 2, 0) }",
    );
    let live = LiveStage::new(crate::UsdSnippet::new(source.as_str()).open_stage()?);
    let revision = CanonicalSourceRevision::capture(&live).expect("source");
    assert_eq!(
        CanonicalStaticMeshInput::requires_evaluation(&live, revision, "/Parent/Leaf"),
        Some(true)
    );
    assert!(CanonicalStaticMeshInput::capture(&live, revision, "/Parent/Leaf", 100_000).is_none());
    let evaluated =
        CanonicalStaticMeshInput::capture_at(&live, revision, "/Parent/Leaf", Some(10.0), 100_000)
            .expect("animated transform");
    assert_eq!(
        evaluated.world_from_local().transform_point3(Vec3::ZERO),
        Vec3::new(20.0, 2.0, 0.0)
    );
    assert!(evaluated.prepare_at(&live, Some(0.0)).is_none());
    let current =
        CanonicalStaticMeshInput::capture_at(&live, revision, "/Parent/Leaf", Some(10.0), 100_000)
            .expect("current");
    assert!(current.prepare_at(&live, Some(10.0)).is_some());
    Ok(())
}

fn skin_fixture(influences: usize) -> String {
    let names = (0..influences)
        .map(|i| format!("\"J{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let identity = "((1,0,0,0),(0,1,0,0),(0,0,1,0),(0,0,0,1))";
    let matrices = vec![identity; influences].join(", ");
    let translations = vec!["(2,0,0)"; influences].join(", ");
    let rotations = vec!["(1,0,0,0)"; influences].join(", ");
    let scales = vec!["(1,1,1)"; influences].join(", ");
    let indices = (0..3)
        .flat_map(|_| 0..influences)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let weights = vec![(1.0f32 / influences as f32).to_string(); 3 * influences].join(", ");
    format!(
        r#"#usda 1.0
    (
        upAxis = "Y"
    )
    def SkelRoot "Rig" {{
        def Skeleton "Skel" {{
            uniform token[] joints = [{names}]
            uniform matrix4d[] bindTransforms = [{matrices}]
            uniform matrix4d[] restTransforms = [{matrices}]
            rel skel:animationSource = </Rig/Anim>
        }}
        def SkelAnimation "Anim" {{
            uniform token[] joints = [{names}]
            float3[] translations = [{translations}]
            quatf[] rotations = [{rotations}]
            half3[] scales = [{scales}]
            uniform token[] blendShapes = ["Raise"]
            float[] blendShapeWeights = [0.5]
        }}
        def BlendShape "Raise" {{
            uniform vector3f[] offsets = [(0,2,0),(0,2,0),(0,2,0)]
        }}
        def Mesh "Leaf" (prepend apiSchemas = ["SkelBindingAPI"]) {{
            rel skel:skeleton = </Rig/Skel>
            uniform token[] skel:blendShapes = ["Raise"]
            rel skel:blendShapeTargets = </Rig/Raise>
            uniform token subdivisionScheme = "none"
            point3f[] points = [(0,0,0),(1,0,0),(0,1,0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0,1,2]
            int[] primvars:skel:jointIndices = [{indices}] (
                interpolation = "vertex"
                elementSize = {influences}
            )
            float[] primvars:skel:jointWeights = [{weights}] (
                interpolation = "vertex"
                elementSize = {influences}
            )
            matrix4d primvars:skel:geomBindTransform = ((1,0,0,0),(0,1,0,0),(0,0,1,0),(0,0,0,1))
            uniform token primvars:skel:skinningMethod = "classicLinear"
        }}
    }}"#
    )
}

#[test]
fn canonical_standard_and_extended_skin_morph_source_does_not_need_ecs() -> anyhow::Result<()> {
    for width in [4, 8, 16] {
        let fixture = skin_fixture(width);
        let live = LiveStage::new(crate::UsdSnippet::new(fixture.as_str()).open_stage()?);
        let revision = CanonicalSourceRevision::capture(&live).expect("source");
        assert_eq!(
            CanonicalStaticMeshInput::requires_evaluation(&live, revision, "/Rig/Leaf"),
            Some(true)
        );
        let result =
            CanonicalStaticMeshInput::capture_at(&live, revision, "/Rig/Leaf", Some(0.0), 100_000)
                .expect("qualified deformation");
        let (min, max) = result.local_bounds();
        assert!((min - Vec3::new(2.0, 1.0, 0.0)).length() < 1e-5);
        assert!((max - Vec3::new(3.0, 2.0, 0.0)).length() < 1e-5);
        assert!(result.prepare_at(&live, Some(0.0)).is_some());
        assert!(
            CanonicalStaticMeshInput::capture_at(&live, revision, "/Rig/Leaf", Some(0.0), 10)
                .is_none()
        );
    }
    Ok(())
}

#[test]
fn native_proxy_pose_uses_scene_occurrence_not_prototype_namespace() -> anyhow::Result<()> {
    let stage = crate::UsdSnippet::new(
        r#"#usda 1.0
    (
        upAxis = "Y"
    )
    def Xform "Source" {
        def Mesh "Leaf" {
            uniform token subdivisionScheme = "none"
            point3f[] points = [(0,0,0),(1,0,0),(0,1,0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0,1,2]
        }
    }
    def Xform "A" (
        instanceable = true
        prepend references = </Source>
    ) {
        double3 xformOp:translate = (10,0,0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
    def Xform "B" (
        instanceable = true
        prepend references = </Source>
    ) {
        double3 xformOp:translate = (20,0,0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
    "#,
    )
    .open_stage()?;
    let live = LiveStage::new(stage);
    let revision = CanonicalSourceRevision::capture(&live).expect("source");
    assert!(
        live.stage
            .prim(openusd::sdf::path("/A/Leaf")?)?
            .is_instance_proxy()?
    );
    let a = CanonicalStaticMeshInput::capture(&live, revision, "/A/Leaf", 100_000)
        .expect("first proxy");
    let b = CanonicalStaticMeshInput::capture(&live, revision, "/B/Leaf", 100_000)
        .expect("second proxy");
    assert_eq!(a.local_bounds(), b.local_bounds());
    assert_eq!(
        a.world_from_local().transform_point3(Vec3::ZERO),
        Vec3::new(10.0, 0.0, 0.0)
    );
    assert_eq!(
        b.world_from_local().transform_point3(Vec3::ZERO),
        Vec3::new(20.0, 0.0, 0.0)
    );
    assert!(a.prepare(&live).is_some());
    assert!(b.prepare(&live).is_some());
    Ok(())
}

#[test]
fn tessellation_proof_accepts_translation_but_rejects_diagonal_change() -> anyhow::Result<()> {
    let stage = crate::UsdSnippet::new(
        r#"#usda 1.0
    def Mesh "Quad" {
        uniform token subdivisionScheme = "none"
        point3f[] points = [(0,0,0),(2,0,0),(2,1,0),(0,1,0)]
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0,1,2,3]
    }
    "#,
    )
    .open_stage()?;
    let path = openusd::sdf::path("/Quad")?;
    let read = crate::read::geom::read_mesh(&stage, &path)?.expect("quad");
    let topology = super::source_triangles(&crate::mesh::mesh_from_usd(&read), &read).unwrap();
    let mut translated = read.clone();
    for p in &mut translated.points {
        p[0] += 5.0;
    }
    assert_eq!(
        topology,
        super::source_triangles(&crate::mesh::mesh_from_usd(&translated), &translated).unwrap()
    );
    let mut deformed = read;
    deformed.points[2] = [3.0, 1.0, 0.0];
    assert_ne!(
        topology,
        super::source_triangles(&crate::mesh::mesh_from_usd(&deformed), &deformed).unwrap()
    );
    Ok(())
}
