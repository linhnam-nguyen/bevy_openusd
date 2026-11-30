use super::super::{ScenePayloadCatalog, ScenePayloadDescriptor};
use super::*;
use crate::cache::contract::{
    CachedTransform, SceneCacheAddress, SceneCacheBlobRef, SceneCacheEntry, SceneCacheEntryKind,
    SceneCacheOccurrence, SceneCacheState,
};
use bevy::asset::Assets;
use bevy::mesh::Mesh;
use usd_model::{BlobId, Bounds3, HashDigest};
use usd_project::{SceneMemberId, ScenePlacementTransform};

fn key(scene_id: SceneId, value: u8) -> ScenePayloadKey {
    ScenePayloadKey {
        scene_id,
        blob_hash: HashDigest::new([value; HashDigest::BYTE_LEN]),
    }
}

fn candidates(scene_id: SceneId, count: u8, generation: u64) -> Vec<AnimationPayload> {
    (0..count)
        .map(|value| AnimationPayload {
            key: key(scene_id, value),
            generation,
            cpu_bytes: 1,
            gpu_bytes: 1,
        })
        .collect()
}

fn catalog(
    scene_id: SceneId,
    generation: u64,
    address: Option<SceneCacheAddress>,
) -> ScenePayloadCatalog {
    let mut catalog = ScenePayloadCatalog {
        scene_id: Some(scene_id),
        generation: Some(generation),
        ..Default::default()
    };
    if let Some(address) = address {
        catalog.by_key.insert(
            key(scene_id, 1),
            vec![ScenePayloadDescriptor {
                address,
                prim_path: "/World/Node1".to_owned(),
                material: None,
                animation: Some(SceneCacheBlobRef {
                    blob_id: BlobId(key(scene_id, 1).blob_hash.to_hex()),
                    byte_size: 8,
                }),
            }],
        );
    }
    catalog
}

fn animated_entry(
    scene_id: SceneId,
    value: u8,
    cacheable: bool,
    kind: SceneCacheEntryKind,
) -> SceneCacheEntry {
    let hash = key(scene_id, value).blob_hash;
    SceneCacheEntry {
        address: SceneCacheAddress {
            scene_id,
            occurrence: SceneCacheOccurrence::PrimPath(format!("/World/Node{value}")),
        },
        parent: None,
        transform: CachedTransform::Placement(ScenePlacementTransform::IDENTITY),
        bounds: Some(Bounds3 {
            min: [-1.0; 3],
            max: [1.0; 3],
        }),
        cacheable,
        bim_enabled: false,
        geometry: Some(SceneCacheBlobRef {
            blob_id: BlobId(hash.to_hex()),
            byte_size: 8,
        }),
        material: None,
        animation: Some(SceneCacheBlobRef {
            blob_id: BlobId(hash.to_hex()),
            byte_size: 8,
        }),
        semantic_key: None,
        kind,
        content_hash: Some(hash),
        hierarchy: Default::default(),
    }
}

#[test]
fn rebuild_requires_cacheable_owned_prim_animation_rows() {
    let scene = SceneId::new_v4();
    let valid = animated_entry(
        scene,
        1,
        true,
        SceneCacheEntryKind::OwnedPrim {
            prim_path: "/World/Node1".to_owned(),
        },
    );
    let non_cacheable = animated_entry(
        scene,
        2,
        false,
        SceneCacheEntryKind::OwnedPrim {
            prim_path: "/World/Node2".to_owned(),
        },
    );
    let child_scene = animated_entry(
        scene,
        3,
        true,
        SceneCacheEntryKind::ChildScene {
            scene_id: SceneId::new_v4(),
            member_id: SceneMemberId::new_v4(),
        },
    );
    let presentation = SceneCachePresentation {
        scene_id: scene,
        generation: 7,
        state: SceneCacheState::Ready,
        entries: vec![valid, non_cacheable, child_scene],
    };
    let mut state = AnimationResidencyState::default();

    let cached_catalog = catalog(scene, 7, Some(presentation.entries[0].address.clone()));
    state.rebuild(&presentation, Some(&cached_catalog));

    assert_eq!(state.candidates.len(), 1);
    assert_eq!(state.candidates[0].key, key(scene, 1));
}

#[test]
fn rebuild_requires_matching_scene_animation_payload_identity() {
    let scene = SceneId::new_v4();
    let entry = animated_entry(
        scene,
        1,
        true,
        SceneCacheEntryKind::OwnedPrim {
            prim_path: "/World/Node1".to_owned(),
        },
    );
    let presentation = SceneCachePresentation {
        scene_id: scene,
        generation: 7,
        state: SceneCacheState::Ready,
        entries: vec![entry.clone()],
    };
    let cases = [
        ("none", None, 0),
        (
            "wrong scene",
            Some(catalog(SceneId::new_v4(), 7, Some(entry.address.clone()))),
            0,
        ),
        (
            "wrong generation",
            Some(catalog(scene, 8, Some(entry.address.clone()))),
            0,
        ),
        ("missing address", Some(catalog(scene, 7, None)), 0),
        (
            "matching address",
            Some(catalog(scene, 7, Some(entry.address.clone()))),
            1,
        ),
    ];
    for (case, cached_payloads, expected) in cases {
        let mut state = AnimationResidencyState::default();
        state.rebuild(&presentation, cached_payloads.as_ref());
        assert_eq!(state.candidates.len(), expected, "{case}");
    }
}

#[test]
fn hydration_error_or_source_fallback_is_fail_closed() {
    let scene = SceneId::new_v4();
    let presentation = SceneCachePresentation {
        scene_id: scene,
        generation: 7,
        state: SceneCacheState::FallbackRequired,
        entries: vec![animated_entry(
            scene,
            1,
            true,
            SceneCacheEntryKind::OwnedPrim {
                prim_path: "/World/Node1".to_owned(),
            },
        )],
    };
    let mut state = AnimationResidencyState::default();
    // Hydration errors and source fallback do not install payload evidence.
    state.rebuild(&presentation, None);
    assert!(state.candidates.is_empty());
}

#[test]
fn animation_window_is_bounded_and_rotates_fairly() {
    let scene = SceneId::new_v4();
    let mut authority = ResidencyAuthority::default();
    authority.install_scene(scene, 7, Vec::new());
    let mut state = AnimationResidencyState {
        scene_id: Some(scene),
        generation: Some(7),
        candidates: candidates(scene, 96, 7),
        ..Default::default()
    };

    state.advance(&mut authority);
    assert_eq!(state.active.len(), ANIMATION_LOOKAHEAD);
    assert_eq!(authority.queue_len(), ANIMATION_LOOKAHEAD);
    state.advance(&mut authority);
    assert_eq!(state.active.len(), ANIMATION_LOOKAHEAD);
    assert!(state.active.contains_key(&key(scene, 64)));
    assert!(!state.active.contains_key(&key(scene, 95)));
}

#[test]
fn paused_animation_window_is_bounded_and_stable() {
    let scene = SceneId::new_v4();
    let mut authority = ResidencyAuthority::default();
    authority.install_scene(scene, 7, Vec::new());
    let mut state = AnimationResidencyState {
        scene_id: Some(scene),
        generation: Some(7),
        candidates: candidates(scene, 96, 7),
        ..Default::default()
    };

    state.request_window(&mut authority);
    assert_eq!(state.active.len(), ANIMATION_LOOKAHEAD);
    assert_eq!(authority.queue_len(), ANIMATION_LOOKAHEAD);
    let initial = state.active.clone();
    for _ in 0..4 {
        state.request_window(&mut authority);
        assert_eq!(state.active, initial);
        assert_eq!(state.cursor, 0);
        assert_eq!(authority.queue_len(), ANIMATION_LOOKAHEAD);
    }
    state.release(&mut authority);
    assert!(state.active.is_empty());
    assert!(
        authority
            .reasons(&key(scene, 0))
            .is_none_or(|reasons| reasons.is_empty())
    );
}

#[test]
fn installed_scene_requests_animation_before_play() {
    let scene = SceneId::new_v4();
    let entry = animated_entry(
        scene,
        1,
        true,
        SceneCacheEntryKind::OwnedPrim {
            prim_path: "/World/Node1".to_owned(),
        },
    );
    let cached_catalog = catalog(scene, 7, Some(entry.address.clone()));
    let mut authority = ResidencyAuthority::default();
    authority.install_scene(scene, 7, Vec::new());
    let mut app = App::new();
    app.insert_resource(authority)
        .insert_resource(cached_catalog)
        .insert_resource(SceneCachePresentation {
            scene_id: scene,
            generation: 7,
            state: SceneCacheState::Ready,
            entries: vec![entry],
        })
        .init_resource::<UsdStageTime>()
        .init_resource::<AnimationResidencyState>()
        .add_systems(Update, sync_animation_residency);

    app.update();
    assert!(!app.world().resource::<UsdStageTime>().playing);
    assert!(
        app.world()
            .resource::<ResidencyAuthority>()
            .reasons(&key(scene, 1))
            .is_some_and(|reasons| reasons.contains(&ResidencyReason::AnimationRequired))
    );

    app.world_mut().remove_resource::<SceneCachePresentation>();
    app.update();
    assert!(
        app.world()
            .resource::<ResidencyAuthority>()
            .reasons(&key(scene, 1))
            .is_none_or(|reasons| reasons.is_empty())
    );
}

#[test]
fn stale_animation_generation_is_rejected_without_a_reason() {
    let scene = SceneId::new_v4();
    let mut authority = ResidencyAuthority::default();
    authority.install_scene(scene, 8, Vec::new());
    let mut state = AnimationResidencyState {
        scene_id: Some(scene),
        generation: Some(7),
        candidates: candidates(scene, 1, 7),
        ..Default::default()
    };

    state.advance(&mut authority);
    assert!(state.active.is_empty());
    assert!(authority.reasons(&key(scene, 0)).is_none());
}

#[test]
fn active_window_expansion_supplements_a_resident_non_animation_payload() {
    let scene = SceneId::new_v4();
    let key = key(scene, 1);
    let mut authority = ResidencyAuthority::default();
    let mut assets = Assets::<Mesh>::default();
    authority.install_scene(scene, 9, Vec::new());
    assert!(authority.request_reason(key, ResidencyReason::Selected, 9, 8, 8));
    let geometry = authority.begin_next_load().expect("geometry load");
    assert!(authority.complete_cpu(key, geometry.generation, 8, 8));
    assert_eq!(authority.pump_uploads(&mut assets, None), vec![key]);
    let resident_mesh = authority.render_asset_id(&key).expect("resident mesh");

    let mut state = AnimationResidencyState {
        scene_id: Some(scene),
        generation: Some(9),
        candidates: vec![AnimationPayload {
            key,
            generation: 9,
            cpu_bytes: 8,
            gpu_bytes: 8,
        }],
        ..Default::default()
    };
    state.advance(&mut authority);

    assert_eq!(authority.queue_len(), 1);
    assert_eq!(authority.render_asset_id(&key), Some(resident_mesh));
    assert!(authority.begin_next_load().is_some());
    assert!(authority.in_flight_mask(&key).animation);
}
