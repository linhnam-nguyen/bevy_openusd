use super::*;
use crate::cache::hydration::ActiveProjectCacheContext;
use crate::cache::{ProjectCacheIdentity, ProjectCacheTarget};
use crate::viewport::rendering::governor::{
    FrameSampleCondition, GovernorFrameSample, ViewQualityGovernor,
};
use crate::viewport::stage::SceneCacheOwnershipContext;
use bevy::asset::RenderAssetUsages;
use bevy::mesh::PrimitiveTopology;
use std::time::{Duration, Instant};
use usd_model::HashDigest;
use usd_project::SceneId;
use viewport_protocol::{QualityFloor, QualityPolicy};

#[test]
fn default_budget_matches_bevy_upload_throttle() {
    let budgets = ResidencyBudgets::default();
    assert_eq!(
        budgets.upload_bytes_per_frame,
        DEFAULT_UPLOAD_BYTES_PER_FRAME
    );
}

#[test]
fn lifecycle_retirement_rejects_stale_residency_completion() {
    let scene = SceneId::new_v4();
    let key = ScenePayloadKey {
        scene_id: scene,
        blob_hash: HashDigest::new([9; HashDigest::BYTE_LEN]),
    };
    let mut authority = ResidencyAuthority::default();
    authority.install_scene(scene, 41, Vec::new());
    assert!(authority.request_reason(key, ResidencyReason::CameraNear, 41, 8, 8));
    let stale_job = authority.begin_next_load().expect("queued camera payload");

    let mut world = World::new();
    world.insert_resource(authority);
    world.insert_resource(Assets::<Mesh>::default());
    world.init_resource::<ScenePayloadCatalog>();
    retire_scene_cache_resources(&mut world);

    assert!(world.get_resource::<ScenePayloadCatalog>().is_some());
    let mut authority = world.resource_mut::<ResidencyAuthority>();
    assert_eq!(authority.state(&key), None);
    assert_eq!(authority.accounted_bytes(), (0, 0));
    assert!(!authority.complete_cached_cpu(
        stale_job,
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default()
        ),
    ));
}

#[test]
fn scene_v3_owner_root_precedes_legacy_project_cache_root() {
    let scene = SceneId::new_v4();
    let owner_root = std::path::PathBuf::from("/tmp/scene-v3-owner");
    let legacy_root = std::path::PathBuf::from("/tmp/legacy-project-cache");
    let owner = SceneCacheOwnershipContext {
        project_root: owner_root.clone(),
        scene_id: scene,
        config_hash: HashDigest::new([1; HashDigest::BYTE_LEN]),
    };
    let legacy = ActiveProjectCacheContext::from_identity(
        legacy_root.clone(),
        ProjectCacheIdentity {
            target: ProjectCacheTarget::ProjectRoot,
            target_content_hash: HashDigest::new([2; HashDigest::BYTE_LEN]),
            profile: viewport_protocol::RuntimeProfile::NativeMedium,
            config_hash: HashDigest::new([3; HashDigest::BYTE_LEN]),
        },
    );

    assert_eq!(
        active_cache_project_root(Some(&owner), Some(&legacy)),
        Some(owner_root)
    );
    assert_eq!(
        active_cache_project_root(None, Some(&legacy)),
        Some(legacy_root)
    );
}

#[test]
fn adaptive_upload_budget_scales_throughput_without_shrinking_hard_ceilings_and_restores_baseline()
{
    let baseline_budgets = ResidencyBudgets::default();
    let mut app = App::new();
    app.insert_resource(ResidencyAuthority::with_budgets(baseline_budgets))
        .insert_resource(RenderAssetBytesPerFrame::new(
            DEFAULT_UPLOAD_BYTES_PER_FRAME,
        ))
        .insert_resource(ViewQualityGovernor::default())
        .add_systems(Update, sync_adaptive_upload_budgets);

    // Fixed policy preserves exact baseline budgets even under slow upload frames.
    let mut now = Instant::now();
    {
        let mut gov = app.world_mut().resource_mut::<ViewQualityGovernor>();
        for _ in 0..12 {
            let _ = gov.observe(
                GovernorFrameSample {
                    epoch: 0,
                    target_frame_ms: 16.666,
                    cpu_duration_ms: 26.0,
                    gpu_duration_ms: Some(4.0),
                    gpu_timing_available: true,
                    upload_duration_ms: Some(18.0),
                    submitted_draw_batches: Some(100),
                    submitted_triangles: Some(50_000),
                    draw_counters_complete: true,
                    includes_gpu_indirect_culling: false,
                    condition: FrameSampleCondition::SteadyState,
                },
                now,
            );
            now += Duration::from_millis(60);
        }
    }
    app.update();
    assert_eq!(
        app.world()
            .resource::<ResidencyAuthority>()
            .budgets()
            .upload_bytes_per_frame,
        DEFAULT_UPLOAD_BYTES_PER_FRAME
    );
    assert_eq!(
        app.world().resource::<RenderAssetBytesPerFrame>().max_bytes,
        Some(DEFAULT_UPLOAD_BYTES_PER_FRAME)
    );

    // Switch to Adaptive + Upload pressure -> upload throughput throttles down,
    // while hard CPU/GPU ceilings remain untouched.
    {
        let mut gov = app.world_mut().resource_mut::<ViewQualityGovernor>();
        gov.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
        for _ in 0..18 {
            let _ = gov.observe(
                GovernorFrameSample {
                    epoch: 0,
                    target_frame_ms: 16.666,
                    cpu_duration_ms: 26.0,
                    gpu_duration_ms: Some(4.0),
                    gpu_timing_available: true,
                    upload_duration_ms: Some(18.0),
                    submitted_draw_batches: Some(100),
                    submitted_triangles: Some(50_000),
                    draw_counters_complete: true,
                    includes_gpu_indirect_culling: false,
                    condition: FrameSampleCondition::SteadyState,
                },
                now,
            );
            now += Duration::from_millis(60);
        }
    }
    app.update();
    let throttled_budgets = app.world().resource::<ResidencyAuthority>().budgets();
    assert!(throttled_budgets.upload_bytes_per_frame < DEFAULT_UPLOAD_BYTES_PER_FRAME);
    assert_eq!(throttled_budgets.cpu_bytes, baseline_budgets.cpu_bytes);
    assert_eq!(throttled_budgets.gpu_bytes, baseline_budgets.gpu_bytes);
    assert_eq!(
        app.world().resource::<RenderAssetBytesPerFrame>().max_bytes,
        Some(throttled_budgets.upload_bytes_per_frame)
    );

    // Even when throttled below a single mesh's footprint, pump_uploads preserves
    // single-item forward progress rather than stalling permanently.
    {
        let scene = SceneId::new_v4();
        let key = ScenePayloadKey {
            scene_id: scene,
            blob_hash: HashDigest::new([7; HashDigest::BYTE_LEN]),
        };
        let mut oversized_mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        );
        oversized_mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        );
        let mut authority = app.world_mut().resource_mut::<ResidencyAuthority>();
        authority.set_upload_bytes_per_frame(1);
        authority.install_scene(scene, 1, Vec::new());
        assert!(authority.request_reason(key, ResidencyReason::CameraNear, 1, 1024, 1024));
        let job = authority.begin_next_load().expect("queued job");
        assert!(authority.complete_cached_cpu(job, oversized_mesh));
        let mut mesh_assets = Assets::<Mesh>::default();
        let uploaded = authority.pump_uploads(&mut mesh_assets, Some(1));
        assert_eq!(uploaded, vec![key]);
        // Restore the throttled budget before testing Fixed restoration below.
        authority.set_upload_bytes_per_frame(throttled_budgets.upload_bytes_per_frame);
    }

    // Returning to Fixed restores exact baseline upload budgets immediately.
    app.world_mut()
        .resource_mut::<ViewQualityGovernor>()
        .sync_configuration(QualityPolicy::Fixed, QualityFloor::Low);
    app.update();
    assert_eq!(
        app.world()
            .resource::<ResidencyAuthority>()
            .budgets()
            .upload_bytes_per_frame,
        DEFAULT_UPLOAD_BYTES_PER_FRAME
    );
    assert_eq!(
        app.world().resource::<RenderAssetBytesPerFrame>().max_bytes,
        Some(DEFAULT_UPLOAD_BYTES_PER_FRAME)
    );
}
