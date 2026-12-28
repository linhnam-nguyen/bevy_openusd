use super::*;
use bevy::camera::primitives::Frustum;
use bevy::math::Vec4;
use bevy::shape::{HalfSpace, ViewFrustum};
use usd_model::{BlobId, HashDigest};
use usd_project::{SceneId, SceneMemberId, ScenePlacementTransform};

use crate::viewport::rendering::residency::camera::CameraSample;

fn payload(x: f64, key: u8) -> SceneSpatialPayload {
    let scene_id = SceneId::new_v4();
    SceneSpatialPayload {
        address: SceneCacheAddress {
            scene_id,
            occurrence: crate::cache::contract::SceneCacheOccurrence::Member(
                SceneMemberId::new_v4(),
            ),
        },
        payload_key: ScenePayloadKey {
            scene_id,
            blob_hash: HashDigest::new([key; HashDigest::BYTE_LEN]),
        },
        transform: ScenePlacementTransform::IDENTITY,
        bounds: Bounds3 {
            min: [x, 0.0, 0.0],
            max: [x + 1.0, 1.0, 1.0],
        },
        cpu_bytes: 4,
        gpu_bytes: 8,
    }
}

#[test]
fn rtree_returns_only_intersecting_camera_candidates() {
    let near = payload(0.0, 1);
    let far = payload(100.0, 2);
    let index = CameraCandidateIndex::from_payloads(vec![near.clone(), far]);
    let found = index
        .candidates(CameraRegion::around([0.0, 0.0, 0.0], 2.0, 0.0))
        .map(|entry| entry.payload_key.clone())
        .collect::<Vec<_>>();
    assert_eq!(found, vec![near.payload_key]);
}

#[test]
fn non_finite_bounds_are_normalized_to_a_safe_origin_box() {
    let mut entry = payload(0.0, 3);
    entry.bounds = Bounds3 {
        min: [f64::NAN; 3],
        max: [f64::INFINITY; 3],
    };
    let index = CameraCandidateIndex::from_payloads(vec![entry]);
    assert_eq!(index.len(), 1);
    assert_eq!(
        index
            .candidates(CameraRegion::around([0.0; 3], 1.0, 0.0))
            .count(),
        1
    );
}

#[test]
fn scene_payloads_compose_ancestor_transform_for_camera_space() {
    let scene_id = SceneId::new_v4();
    let parent_transform = ScenePlacementTransform::from_trs(
        [10.0, 2.0, 0.0],
        [
            std::f64::consts::FRAC_1_SQRT_2,
            0.0,
            0.0,
            std::f64::consts::FRAC_1_SQRT_2,
        ],
        [2.0, 1.0, 1.0],
    );
    let child_transform = ScenePlacementTransform::from_translation([1.0, 0.0, 0.0]);
    let parent_address = SceneCacheAddress {
        scene_id,
        occurrence: crate::cache::contract::SceneCacheOccurrence::PrimPath(
            "/SceneRoot/Parent".to_owned(),
        ),
    };
    let child_address = SceneCacheAddress {
        scene_id,
        occurrence: crate::cache::contract::SceneCacheOccurrence::PrimPath(
            "/SceneRoot/Parent/Child".to_owned(),
        ),
    };
    let parent = cache_entry(
        parent_address,
        None,
        CachedTransform::Placement(parent_transform),
        None,
    );
    let child = cache_entry(
        child_address,
        Some(0),
        CachedTransform::Placement(child_transform),
        Some(Bounds3 {
            min: [0.0; 3],
            max: [1.0; 3],
        }),
    );
    let payloads = scene_payloads(&[parent, child]);
    assert_eq!(payloads.len(), 1);
    let payload = &payloads[0];
    let expected =
        DMat4::from_cols_array(&parent_transform.0) * DMat4::from_cols_array(&child_transform.0);
    assert_eq!(payload.transform.0, expected.to_cols_array());
    assert!((payload.bounds.min[0] - 9.0).abs() <= 1e-5);
    assert!(payload.bounds.min[1] > 1.0);
    assert!(payload.admitted_to(&admission([10.0, 4.0, 0.0])));
    assert!(!payload.admitted_to(&admission([0.0; 3])));
    let index = CameraCandidateIndex::from_payloads(payloads);
    assert_eq!(
        index
            .candidates(CameraRegion::around([10.0, 4.0, 0.0], 1.0, 0.0))
            .count(),
        1
    );
    assert_eq!(
        index
            .candidates(CameraRegion::around([0.0; 3], 1.0, 0.0))
            .count(),
        0
    );

    let origin = 10_000_000_000.25;
    let projected = scene_payloads(&[cache_entry(
        SceneCacheAddress {
            scene_id,
            occurrence: crate::cache::contract::SceneCacheOccurrence::PrimPath("/Large".into()),
        },
        None,
        CachedTransform::Placement(ScenePlacementTransform::from_translation([
            origin, 0.0, 0.0,
        ])),
        Some(Bounds3 {
            min: [0.0; 3],
            max: [1.0; 3],
        }),
    )]);
    assert_eq!(
        projected[0].bounds.min[0], origin,
        "camera bounds preserve sub-metre offsets far from origin"
    );
    assert_eq!(projected[0].bounds.max[0], origin + 1.0);
    let far_index = CameraCandidateIndex::from_payloads(projected);
    assert_eq!(
        far_index
            .candidates(CameraRegion::around([origin + 0.5, 0.5, 0.5], 0.0, 0.0))
            .count(),
        1
    );
    let plane = Frustum(ViewFrustum {
        half_spaces: [HalfSpace::new(Vec4::new(1.0, 0.0, 0.0, -1.0)); 6],
    });
    assert!(
        intersects_frustum([0.0; 3], [1.0; 3], &plane),
        "touching candidates stay admitted"
    );
    assert!(!intersects_frustum([0.0; 3], [0.5; 3], &plane));
}

fn cache_entry(
    address: SceneCacheAddress,
    parent: Option<u32>,
    transform: CachedTransform,
    bounds: Option<Bounds3>,
) -> SceneCacheEntry {
    let content_hash = HashDigest::new([8; HashDigest::BYTE_LEN]);
    SceneCacheEntry {
        address,
        parent,
        transform,
        bounds,
        cacheable: true,
        bim_enabled: false,
        geometry: Some(crate::cache::contract::SceneCacheBlobRef {
            blob_id: BlobId("8".repeat(64)),
            byte_size: 4,
        }),
        material: None,
        animation: None,
        semantic_key: None,
        kind: crate::cache::contract::SceneCacheEntryKind::OwnedPrim {
            prim_path: "/SceneRoot/Test".to_owned(),
        },
        content_hash: Some(content_hash),
        hierarchy: Default::default(),
    }
}

fn admission(position: [f64; 3]) -> CameraAdmission {
    CameraAdmission {
        sample: CameraSample {
            position,
            search_radius: 0.0,
            preload_margin: 0.0,
            ..CameraSample::default()
        },
        frustum: Frustum(ViewFrustum {
            half_spaces: [HalfSpace::new(Vec4::new(1.0, 0.0, 0.0, f32::INFINITY)); 6],
        }),
        section_box: None,
    }
}

#[test]
fn stage_camera_space_matches_orthographic_and_perspective_pixels_across_meters_per_unit() {
    use bevy::prelude::{Quat, Transform};

    let meter_bounds = Bounds3 {
        min: [-5.0, -5.0, -5.0],
        max: [5.0, 5.0, 5.0],
    };
    let millimeter_bounds = Bounds3 {
        min: [-5000.0, -5000.0, -5000.0],
        max: [5000.0, 5000.0, 5000.0],
    };
    let meter_root = Transform::IDENTITY;
    let mm_zup_root =
        Transform::from_rotation(Quat::from_rotation_x(-core::f32::consts::FRAC_PI_2))
            .with_scale(Vec3::splat(0.001));

    let cam_pos = Vec3::new(0.0, 0.0, 50.0);
    let cam_forward = Vec3::NEG_Z;
    let meter_space = StageCameraSpace::from_camera(meter_root, cam_pos, cam_forward);
    let mm_space = StageCameraSpace::from_camera(mm_zup_root, cam_pos, cam_forward);

    // Orthographic: y_scale = 2 / 100 m = 0.02, viewport height = 1000 px.
    // A ±5 m cube has bounding radius 5*sqrt(3) ≈ 8.660254 m -> ~173.205 px,
    // NEVER inflated 1,000x (~173,205 px) on a metersPerUnit = 0.001 stage.
    let ortho_m = meter_space.project_bounds(meter_bounds, 0.02, 1000.0, true);
    let ortho_mm = mm_space.project_bounds(millimeter_bounds, 0.02, 1000.0, true);
    assert!(ortho_m.in_front && ortho_mm.in_front);
    assert!(
        (ortho_m.pixels - ortho_mm.pixels).abs() < 1.0e-3,
        "orthographic pixels must match across metersPerUnit=1.0 ({}) and 0.001 ({})",
        ortho_m.pixels,
        ortho_mm.pixels
    );
    assert!(
        ortho_mm.pixels < 200.0,
        "millimetre orthographic pixels must not be inflated 1000x, got {}",
        ortho_mm.pixels
    );

    // Perspective: identical pixels and world-metre distance across both scales.
    let persp_m = meter_space.project_bounds(meter_bounds, 2.0, 1000.0, false);
    let persp_mm = mm_space.project_bounds(millimeter_bounds, 2.0, 1000.0, false);
    assert!(persp_m.in_front && persp_mm.in_front);
    assert!(
        (persp_m.pixels - persp_mm.pixels).abs() < 1.0e-3,
        "perspective pixels must match across scales: {} vs {}",
        persp_m.pixels,
        persp_mm.pixels
    );
    assert!(
        (persp_m.distance_world - persp_mm.distance_world).abs() < 1.0e-3,
        "world distance must match in metres across scales: {} vs {}",
        persp_m.distance_world,
        persp_mm.distance_world
    );

    // Behind-camera bounds must report in_front == false across both scales.
    let behind_m = StageCameraSpace::from_camera(meter_root, cam_pos, Vec3::Z).project_bounds(
        meter_bounds,
        0.02,
        1000.0,
        true,
    );
    let behind_mm = StageCameraSpace::from_camera(mm_zup_root, cam_pos, Vec3::Z).project_bounds(
        millimeter_bounds,
        0.02,
        1000.0,
        true,
    );
    assert!(!behind_m.in_front && !behind_mm.in_front);

    // Camera inside bounds clamps distance_world safely to 0.001 m (never 0.001 mm).
    let inside_mm = StageCameraSpace::from_camera(mm_zup_root, Vec3::ZERO, cam_forward)
        .project_bounds(millimeter_bounds, 2.0, 1000.0, false);
    assert!((inside_mm.distance_world - 0.001).abs() < 1.0e-9);
    assert!(inside_mm.pixels.is_finite());
}
