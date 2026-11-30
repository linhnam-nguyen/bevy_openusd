use super::*;
use crate::cache::contract::{
    CachedTransform, SCENE_CACHE_INDEX_SCHEMA_VERSION, SceneCacheAddress, SceneCacheBlobRef,
    SceneCacheEntry, SceneCacheOccurrence,
};
use usd_model::{BlobId, Bounds3};
use usd_project::{SceneId, ScenePlacementTransform};

fn index() -> SceneCacheIndex {
    let scene_id = SceneId::new_v4();
    let path = "/World/Body".to_owned();
    SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 1,
        entries: vec![SceneCacheEntry {
            address: SceneCacheAddress {
                scene_id,
                occurrence: SceneCacheOccurrence::PrimPath(path.clone()),
            },
            parent: None,
            transform: CachedTransform::Placement(ScenePlacementTransform::IDENTITY),
            bounds: Some(Bounds3 {
                min: [0.0; 3],
                max: [1.0; 3],
            }),
            cacheable: true,
            bim_enabled: false,
            geometry: Some(SceneCacheBlobRef {
                blob_id: BlobId("fixture-mesh".to_owned()),
                byte_size: 1,
            }),
            material: None,
            animation: None,
            semantic_key: None,
            kind: SceneCacheEntryKind::OwnedPrim { prim_path: path },
            content_hash: None,
            hierarchy: crate::cache::contract::CachedHierarchyMetadata {
                metadata_populated: true,
                authored_visible: true,
                ..Default::default()
            },
        }],
    }
}

fn fixture(extra: &str) -> Result<(tempfile::TempDir, Stage)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rigid.usda");
    std::fs::write(
        &path,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "World"
    startTimeCode = 10
    endTimeCode = 58
    timeCodesPerSecond = 24
    upAxis = "Y"
)
def Xform "World" {{
    double3 xformOp:translate.timeSamples = {{10: (0,0,0), 58: (10,0,0)}}
    uniform token[] xformOpOrder = ["xformOp:translate"]
    {extra}
    def Mesh "Body" {{
        point3f[] points = [(0,0,0), (1,0,0), (0,1,0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0,1,2]
        uniform token subdivisionScheme = "none"
    }}
}}
"#
        ),
    )?;
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path.to_str().expect("UTF-8 test path"))?;
    Ok((dir, stage))
}

#[test]
fn rigid_cached_samples_match_composed_linear_and_held() -> Result<()> {
    let (_dir, stage) = fixture("")?;
    let domain = SceneTimelineDomain::from_stage(&stage, true)?;
    for (mode, midpoint) in [
        (InterpolationType::Linear, 5.0),
        (InterpolationType::Held, 0.0),
    ] {
        stage.set_interpolation(mode);
        let playback =
            RigidScenePlayback::prepare(&stage, &index(), domain)?.expect("qualified rigid scene");
        assert_eq!(playback.track_count(), 1);
        assert!(playback.matches_geometry("/World/Body", "fixture-mesh"));
        assert!(!playback.matches_geometry("/World/Body", "different"));
        assert_eq!(
            playback.sample("/World/Body", 10.0).unwrap().translation.x,
            0.0
        );
        assert_eq!(
            playback.sample("/World/Body", 34.0).unwrap().translation.x,
            midpoint
        );
        assert_eq!(
            playback.sample("/World/Body", 58.0).unwrap().translation.x,
            10.0
        );
        assert!(playback.sample("/World/Body", f64::NAN).is_none());
        let encoded = serde_json::to_vec(&playback)?;
        let decoded: RigidScenePlayback = serde_json::from_slice(&encoded)?;
        decoded.validate()?;
        assert_eq!(decoded, playback);
        let mut bad = decoded.clone();
        bad.times[1] = bad.times[0];
        assert!(bad.validate().is_err());
        let mut bad = decoded.clone();
        bad.tracks.push(bad.tracks[0].clone());
        assert!(bad.validate().is_err());
    }
    Ok(())
}

#[test]
fn rigid_cache_rejects_unsupported_properties_and_missing_meshes() -> Result<()> {
    let (_dir, stage) =
        fixture("token visibility.timeSamples = {10: \"inherited\", 58: \"invisible\"}")?;
    let domain = SceneTimelineDomain::from_stage(&stage, true)?;
    assert!(RigidScenePlayback::prepare(&stage, &index(), domain)?.is_none());
    let (_dir, stage) = fixture("")?;
    let domain = SceneTimelineDomain::from_stage(&stage, true)?;
    let mut missing = index();
    missing.entries.clear();
    assert!(RigidScenePlayback::prepare(&stage, &missing, domain)?.is_none());
    Ok(())
}

#[test]
fn rigid_cache_declines_procedural_geometry_even_with_complete_binding() -> Result<()> {
    let (dir, stage) = fixture("")?;
    drop(stage);
    let path = dir.path().join("rigid.usda");
    let source = std::fs::read_to_string(&path)?;
    // The existing index still covers the same prim path and blob. A
    // procedural type must not enter the explicit-Mesh qualification.
    std::fs::write(
        &path,
        source.replace("def Mesh \"Body\"", "def Cube \"Body\""),
    )?;
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path.to_str().expect("UTF-8 test path"))?;
    let domain = SceneTimelineDomain::from_stage(&stage, true)?;
    assert!(RigidScenePlayback::prepare(&stage, &index(), domain)?.is_none());
    Ok(())
}

#[test]
fn rigid_reference_offset_and_basis_match_native_projection() -> Result<()> {
    use bevy::prelude::{App, Assets, GlobalTransform, Image, Mesh, StandardMaterial, Time};

    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("motion.usda"),
        r#"#usda 1.0
(
    defaultPrim = "Motion"
    startTimeCode = 10
    endTimeCode = 58
    timeCodesPerSecond = 24
    upAxis = "Y"
    metersPerUnit = 1
)
def Xform "Motion" {
    double3 xformOp:rotateXYZ = (0, 0, 30)
    double3 xformOp:scale = (2, 1.5, 1)
    uniform token[] xformOpOrder = ["xformOp:rotateXYZ", "xformOp:scale"]
    def Mesh "Body" {
        double3 xformOp:translate.timeSamples = {10: (0,0,0), 58: (10,0,0)}
        uniform token[] xformOpOrder = ["xformOp:translate"]
        point3f[] points = [(0,0,0), (1,0,0), (0,1,0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0,1,2]
        uniform token subdivisionScheme = "none"
    }
}
"#,
    )?;
    let path = dir.path().join("reference.usda");
    std::fs::write(
        &path,
        r#"#usda 1.0
(
    defaultPrim = "World"
    startTimeCode = 27.5
    endTimeCode = 87.5
    timeCodesPerSecond = 30
    upAxis = "Y"
    metersPerUnit = 1
)
def Xform "World" (
    prepend references = @motion.usda@</Motion> (offset = 15; scale = 1)
) {}
"#,
    )?;
    for mode in [InterpolationType::Linear, InterpolationType::Held] {
        let stage = Stage::builder()
            .schema_registry(openusd_schemas::schema_registry())
            .open(path.to_str().expect("UTF-8 test path"))?;
        stage.set_interpolation(mode);
        assert_eq!(
            stage.time_sample_times("/World/Body.xformOp:translate")?,
            Some(vec![27.5, 87.5]),
            "composed reference offset and source rate must both be applied"
        );
        let domain = SceneTimelineDomain::from_stage(&stage, true)?;
        let playback = RigidScenePlayback::prepare(&stage, &index(), domain)?
            .expect("qualified explicit Mesh with constant nonidentity basis");
        let initial = playback.sample("/World/Body", 27.5).expect("initial pose");
        assert!((initial.scale - Vec3::ONE).length() > 0.1);
        assert!((initial.rotation * Vec3::X - Vec3::X).length() > 0.1);

        let mut app = App::new();
        app.add_plugins(usd_bevy::UsdPlugin)
            .add_plugins(usd_bevy::LiveStagePlugin)
            .add_plugins(bevy::transform::TransformPlugin)
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<Image>>()
            .init_resource::<Assets<StandardMaterial>>()
            .init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>()
            .insert_resource(usd_bevy::ProjectionBudget::unlimited())
            .insert_resource(Time::<()>::default());
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage));
        for _ in 0..512 {
            app.update();
            if app
                .world()
                .resource::<usd_bevy::ProgressiveProjectionState>()
                .readiness()
                == usd_bevy::ProjectionReadiness::Ready
            {
                break;
            }
        }
        assert_eq!(
            app.world()
                .resource::<usd_bevy::ProgressiveProjectionState>()
                .readiness(),
            usd_bevy::ProjectionReadiness::Ready
        );
        for time in [27.5, 42.5, 57.5, 72.5, 87.5] {
            app.world_mut()
                .resource_mut::<usd_bevy::StageTime>()
                .current = time;
            app.update();
            app.update();
            let world = app.world_mut();
            let mut query = world.query::<(&usd_bevy::UsdPrimRef, &GlobalTransform)>();
            let (_, native) = query
                .iter(world)
                .find(|(prim, _)| prim.path == "/World/Body")
                .expect("native mesh projection");
            let cached = playback.sample("/World/Body", time).expect("cached sample");
            let basis = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
            let cached_points = basis.map(|point| cached.transform_point(point));
            let native_points = basis.map(|point| native.transform_point(point));
            if time == 57.5 {
                let authored_midpoint = match mode {
                    InterpolationType::Linear => Vec3::new(5.0 * 3.0_f32.sqrt(), 5.0, 0.0),
                    InterpolationType::Held => Vec3::ZERO,
                };
                assert!((native_points[0] - authored_midpoint).length() < 1e-4);
            }
            let mut max_error = 0.0_f32;
            for (cached, native) in cached_points.into_iter().zip(native_points) {
                let error = (cached - native).length();
                assert!(
                    error < 1e-4,
                    "{mode:?} at {time}: {cached:?} versus {native:?}"
                );
                max_error = max_error.max(error);
            }
            eprintln!(
                "composed {mode:?} at {time}: cached={cached_points:?}, canonical={native_points:?}, max_error={max_error}"
            );
        }
    }
    Ok(())
}
