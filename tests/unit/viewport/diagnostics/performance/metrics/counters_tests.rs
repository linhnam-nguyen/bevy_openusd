use super::*;

#[test]
fn reset_preserves_configuration_flags_and_clears_scan_and_submission_state() {
    let mut counters = RendererCounters {
        configuration_grid_enabled: false,
        grid_structural_rebuilds: 42,
        semantic_snapshot_clones: 15,
        submitted_draw_batches: Some(25),
        draw_counter_status: CounterMeasurementStatus::MeasuredRenderWorld,
        estimated_visible_mesh_entities: 120,
        entity_scan_capped: true,
        entity_scan_frame_age: 7,
        entity_scan_status: CounterMeasurementStatus::Capped,
        last_entity_scan_frame: Some(15),
        last_entity_scan_epoch: Some(3),
        last_observed_upload_frame_id: Some(9),
        ..Default::default()
    };

    counters.reset();

    assert_eq!(counters.grid_structural_rebuilds, 0);
    assert_eq!(counters.semantic_snapshot_clones, 0);
    assert!(!counters.configuration_grid_enabled);
    assert_eq!(counters.submitted_draw_batches, None);
    assert_eq!(
        counters.draw_counter_status,
        CounterMeasurementStatus::Unavailable
    );
    assert_eq!(counters.estimated_visible_mesh_entities, 0);
    assert!(!counters.entity_scan_capped);
    assert_eq!(counters.entity_scan_frame_age, 0);
    assert_eq!(
        counters.entity_scan_status,
        CounterMeasurementStatus::Unavailable
    );
    assert_eq!(counters.last_entity_scan_frame, None);
    assert_eq!(counters.last_entity_scan_epoch, None);
    assert_eq!(counters.last_observed_upload_frame_id, None);
}

#[test]
fn query_latency_percentiles_are_derived_from_completed_samples() {
    let mut counters = RendererCounters::default();
    counters.record_query_latency_ms(9.0);
    counters.record_query_latency_ms(1.0);
    counters.record_query_latency_ms(5.0);

    counters.finalize_query_latency();

    assert_eq!(counters.query_median_latency_ms, Some(5.0));
    assert_eq!(counters.query_p95_latency_ms, Some(8.6));
}

#[test]
fn vsync_clamped_distinguishes_fast_vsync_wait_from_cpu_saturation_and_headless() {
    let target_ms = 16.666;
    // Fast 2 ms CPU frame sleeping on active VSync at ~16.67 ms wall => VSync clamped.
    assert!(is_vsync_clamped_sample(
        SurfaceVsyncMode::Active,
        None,
        Some(16.65),
        2.0,
        target_ms
    ));
    // Heavy 16.5 ms CPU frame at ~16.65 ms wall => genuinely CPU-bound, NOT VSync clamped.
    assert!(!is_vsync_clamped_sample(
        SurfaceVsyncMode::Active,
        None,
        Some(16.65),
        16.5,
        target_ms
    ));
    // Headless / non-VSync target => NEVER VSync clamped.
    assert!(!is_vsync_clamped_sample(
        SurfaceVsyncMode::Inactive,
        None,
        Some(16.65),
        2.0,
        target_ms
    ));
    // Real GPU duration present => NEVER VSync clamped.
    assert!(!is_vsync_clamped_sample(
        SurfaceVsyncMode::Active,
        Some(12.0),
        Some(16.65),
        2.0,
        target_ms
    ));
}

#[test]
fn gpu_duration_sample_deduplicates_unchanged_submissions_across_frames() {
    let mut last_id = None;

    // First completion for submission #1 is emitted once.
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((1, 4.25))),
        Some(4.25)
    );
    // Repeated poll before a newer submission completes returns None (no duplicate skew).
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((1, 4.25))),
        None
    );
    // Advancing to submission #2 emits the fresh GPU duration.
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((2, 5.5))),
        Some(5.5)
    );
    // Clearing samples (e.g. epoch reset) clears the cursor so submission #1 on a new device emits.
    assert_eq!(advance_gpu_duration_sample(&mut last_id, None), None);
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((1, 3.0))),
        Some(3.0)
    );
}

#[test]
fn governor_gpu_freshness_window_bridges_async_gaps_within_same_epoch_only() {
    let mut last = None;
    // Frame 10 receives fresh GPU sample for epoch 1.
    assert_eq!(
        resolve_governor_gpu_duration_ms(&mut last, true, 1, 10, Some(22.0)),
        Some(22.0)
    );
    // Frames 11..=13 reuse same-epoch sample within bounded freshness window.
    for frame in 11..=13 {
        assert_eq!(
            resolve_governor_gpu_duration_ms(&mut last, true, 1, frame, None),
            Some(22.0)
        );
    }
    // Frame 14 exceeds freshness window -> drops to None.
    assert_eq!(
        resolve_governor_gpu_duration_ms(&mut last, true, 1, 14, None),
        None
    );
    // Epoch switch invalidates immediately.
    assert_eq!(
        resolve_governor_gpu_duration_ms(&mut last, true, 1, 15, Some(19.0)),
        Some(19.0)
    );
    assert_eq!(
        resolve_governor_gpu_duration_ms(&mut last, true, 2, 16, None),
        None
    );
    // Disabling GPU timing clears immediately.
    assert_eq!(
        resolve_governor_gpu_duration_ms(&mut last, true, 2, 17, Some(18.0)),
        Some(18.0)
    );
    assert_eq!(
        resolve_governor_gpu_duration_ms(&mut last, false, 2, 18, None),
        None
    );
}

#[test]
fn per_frame_upload_duration_never_feeds_cumulative_totals_or_duplicates() {
    let mut last_frame_id = None;
    let prep_frame_1 = GeometryRenderPreparation {
        render_mesh_prepare_upload_ms: 48.0,
        render_prepared_meshes: 50,
        render_prepared_bytes: 2_000_000,
        render_prepare_windows: 20,
        last_frame_prepare_upload_ms: 0.4,
        last_frame_prepared_meshes: 1,
        last_frame_prepared_bytes: 1024,
        last_frame_id: 20,
    };

    // Emits ONLY the per-frame delta (0.4ms), never the cumulative total (48.0ms).
    assert_eq!(
        advance_per_frame_upload_ms(&mut last_frame_id, Some(&prep_frame_1)),
        Some(0.4)
    );
    // Same render frame ID does not re-emit the previous frame's upload spike.
    assert_eq!(
        advance_per_frame_upload_ms(&mut last_frame_id, Some(&prep_frame_1)),
        None
    );

    let prep_frame_2 = GeometryRenderPreparation {
        render_mesh_prepare_upload_ms: 57.5,
        last_frame_prepare_upload_ms: 9.5,
        last_frame_id: 21,
        ..prep_frame_1
    };
    assert_eq!(
        advance_per_frame_upload_ms(&mut last_frame_id, Some(&prep_frame_2)),
        Some(9.5)
    );
}

#[test]
fn warmup_reset_and_scene_epoch_changes_refresh_entity_scan_on_next_frame() {
    let mut mesh = Mesh::new(
        bevy::mesh::PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );

    let mut app = App::new();
    app.insert_resource(RendererCounters::default())
        .insert_resource(StageInfo {
            activation_generation: 1,
            ..Default::default()
        })
        .init_resource::<Assets<Mesh>>()
        .add_systems(Last, collect_renderer_counters_system);

    let mesh_handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    app.world_mut().spawn(Mesh3d(mesh_handle.clone()));

    // Frame 1 scans immediately.
    app.update();
    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(counters.estimated_visible_mesh_entities, 1);
    assert_eq!(counters.estimated_visible_triangles, 1);
    assert_eq!(counters.entity_scan_frame_age, 0);
    assert_eq!(
        counters.entity_scan_status,
        CounterMeasurementStatus::EstimatedMainWorld
    );

    // Frame 2 does not rescan (stride = 30), marking scan Stale with age 1.
    app.update();
    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(counters.entity_scan_frame_age, 1);
    assert_eq!(counters.entity_scan_status, CounterMeasurementStatus::Stale);

    // Simulate warmup boundary reset on frame 2 -> frame 3 must refresh immediately!
    app.world_mut().resource_mut::<RendererCounters>().reset();
    app.update();
    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(counters.frame_count, 3);
    assert_eq!(counters.estimated_visible_mesh_entities, 1);
    assert_eq!(counters.estimated_visible_triangles, 1);
    assert_eq!(counters.entity_scan_frame_age, 0);
    assert_eq!(
        counters.entity_scan_status,
        CounterMeasurementStatus::EstimatedMainWorld
    );

    // Add a second mesh and advance scene epoch -> frame 4 refreshes immediately!
    app.world_mut().spawn(Mesh3d(mesh_handle));
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.update();
    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(counters.estimated_visible_mesh_entities, 2);
    assert_eq!(counters.estimated_visible_triangles, 2);
    assert_eq!(counters.entity_scan_frame_age, 0);
    assert_eq!(
        counters.entity_scan_status,
        CounterMeasurementStatus::EstimatedMainWorld
    );
}

#[test]
fn entity_scan_reaching_cap_reports_capped_provenance_honestly() {
    let mut app = App::new();
    app.insert_resource(RendererCounters::default())
        .init_resource::<Assets<Mesh>>()
        .add_systems(Last, collect_renderer_counters_system);

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::new(
            bevy::mesh::PrimitiveTopology::TriangleList,
            bevy::asset::RenderAssetUsages::MAIN_WORLD,
        ));
    let batch = vec![Mesh3d(mesh_handle); MAX_BOUNDED_ENTITY_SCAN];
    app.world_mut().spawn_batch(batch);

    app.update();

    let counters = app.world().resource::<RendererCounters>();
    assert!(counters.entity_scan_capped);
    assert_eq!(
        counters.entity_scan_status,
        CounterMeasurementStatus::Capped
    );
    assert_eq!(
        counters.estimated_visible_mesh_entities,
        MAX_BOUNDED_ENTITY_SCAN as u64
    );
}

#[test]
fn render_submission_counters_distinguish_measured_indirect_stale_and_unavailable() {
    use crate::diagnostics::performance::gpu_timestamps;

    let mut app = App::new();
    gpu_timestamps::install(&mut app);
    install_render_telemetry(&mut app);
    app.insert_resource(RendererCounters::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(StageInfo {
            activation_generation: 5,
            ..Default::default()
        })
        .add_systems(Last, collect_renderer_counters_system);

    // Default Fixed policy keeps profiling disabled -> render draw counters are Unavailable.
    let submission_bridge = app.world().resource::<RenderSubmissionBridge>().clone();
    submission_bridge.0.publish(RenderSubmissionCounters {
        submitted_draw_batches: 12,
        main_pass_draw_batches: 8,
        shadow_draw_batches: 4,
        indirect_draw_batches: 0,
        submitted_render_entities: 100,
        submitted_triangles: Some(50_000),
        includes_gpu_indirect_culling: false,
        scene_epoch: 5,
        render_frame_id: 0,
    });
    app.update();

    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(
        counters.draw_counter_status,
        CounterMeasurementStatus::Unavailable
    );
    assert_eq!(counters.submitted_draw_batches, None);

    // Enable Adaptive policy so consumer telemetry gate opens.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = viewport_protocol::QualityPolicy::Adaptive;
    // Publish a render submission with GPU indirect culling (submitted_triangles == None).
    submission_bridge.0.publish(RenderSubmissionCounters {
        submitted_draw_batches: 14,
        main_pass_draw_batches: 10,
        shadow_draw_batches: 4,
        indirect_draw_batches: 3,
        submitted_render_entities: 40,
        submitted_triangles: None,
        includes_gpu_indirect_culling: true,
        scene_epoch: 5,
        render_frame_id: 0,
    });
    app.update();

    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(
        counters.draw_counter_status,
        CounterMeasurementStatus::MeasuredRenderWorld
    );
    assert_eq!(counters.submitted_draw_batches, Some(14));
    assert_eq!(counters.main_pass_draw_batches, Some(10));
    assert_eq!(counters.shadow_draw_batches, Some(4));
    assert_eq!(counters.indirect_draw_batches, Some(3));
    assert_eq!(counters.submitted_triangles, None);
    assert!(counters.includes_gpu_indirect_culling);

    // Without fresh render submissions for > RENDER_SUBMISSION_MAX_FRAME_AGE frames -> Stale.
    for _ in 0..=RENDER_SUBMISSION_MAX_FRAME_AGE {
        app.update();
    }
    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(
        counters.draw_counter_status,
        CounterMeasurementStatus::Stale
    );

    // Advancing scene epoch retires previous-epoch render submission as Stale with None counts.
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 6;
    app.update();
    let counters = app.world().resource::<RendererCounters>();
    assert_eq!(
        counters.draw_counter_status,
        CounterMeasurementStatus::Stale
    );
    assert_eq!(counters.submitted_draw_batches, None);
}

#[test]
fn render_phase_accumulators_account_for_batching_sorted_ranges_and_indirect_culling() {
    use bevy::core_pipeline::core_3d::{
        Opaque3dBatchSetKey, Opaque3dBinKey, TransparentSortingInfo3d,
    };
    use bevy::render::batching::gpu_preprocessing::GpuPreprocessingMode;
    use bevy::render::render_phase::{BinnedRenderPhaseType, DrawFunctionId, InputUniformIndex};
    use bevy::render::render_resource::CachedRenderPipelineId;
    use bevy::render::sync_world::MainEntity;
    use bevy::render::view::RetainedViewEntity;

    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();
    let e4 = world.spawn_empty().id();
    let view_direct = RetainedViewEntity::new(MainEntity::from(e1), None, 0);
    let view_multidraw = RetainedViewEntity::new(MainEntity::from(e4), None, 0);

    // Binned phase: 2 entities in the same batchable bin => 1 draw batch, 2 render entities;
    // 1 unbatchable entity => +1 draw batch, +1 render entity.
    let mut phases = ViewBinnedRenderPhases::<Opaque3d>::default();
    phases.prepare_for_new_frame(view_direct, GpuPreprocessingMode::None);
    let binned = phases.get_mut(&view_direct).expect("direct binned phase");
    let batch_set = Opaque3dBatchSetKey {
        pipeline: CachedRenderPipelineId::INVALID,
        draw_function: DrawFunctionId(0),
        material_bind_group_index: None,
        lightmap_slab: None,
        slabs: default(),
    };
    let bin_key = Opaque3dBinKey {
        asset_id: AssetId::<Mesh>::default().untyped(),
    };
    binned.add(
        batch_set.clone(),
        bin_key.clone(),
        (e1, MainEntity::from(e1)),
        InputUniformIndex(0),
        BinnedRenderPhaseType::BatchableMesh,
    );
    binned.add(
        batch_set.clone(),
        bin_key.clone(),
        (e2, MainEntity::from(e2)),
        InputUniformIndex(1),
        BinnedRenderPhaseType::BatchableMesh,
    );
    binned.add(
        batch_set.clone(),
        bin_key.clone(),
        (e3, MainEntity::from(e3)),
        InputUniformIndex(2),
        BinnedRenderPhaseType::UnbatchableMesh,
    );

    let mut acc = PhaseSubmissionAccumulator::default();
    accumulate_binned_phase(
        binned,
        RenderPassCategory::MainPass,
        false,
        None,
        None,
        &mut acc,
    );
    let direct = acc.finish(7);
    assert_eq!(direct.submitted_draw_batches, 2);
    assert_eq!(direct.main_pass_draw_batches, 2);
    assert_eq!(direct.shadow_draw_batches, 0);
    assert_eq!(direct.indirect_draw_batches, 0);
    assert_eq!(direct.submitted_render_entities, 3);
    assert!(!direct.includes_gpu_indirect_culling);
    // Missing RenderMeshInstances leaves triangle count honestly None rather than fabricating 0.
    assert_eq!(direct.submitted_triangles, None);

    // Multidrawable GPU-culled phase sets indirect_draw_batches and includes_gpu_indirect_culling.
    phases.prepare_for_new_frame(view_multidraw, GpuPreprocessingMode::Culling);
    let multidraw_phase = phases
        .get_mut(&view_multidraw)
        .expect("multidraw binned phase");
    multidraw_phase.add(
        batch_set,
        bin_key,
        (e4, MainEntity::from(e4)),
        InputUniformIndex(0),
        BinnedRenderPhaseType::MultidrawableMesh,
    );
    let mut md_acc = PhaseSubmissionAccumulator::default();
    accumulate_binned_phase(
        multidraw_phase,
        RenderPassCategory::ShadowPass,
        false,
        None,
        None,
        &mut md_acc,
    );
    let md_counters = md_acc.finish(7);
    assert_eq!(md_counters.submitted_draw_batches, 1);
    assert_eq!(md_counters.shadow_draw_batches, 1);
    assert_eq!(md_counters.indirect_draw_batches, 1);
    assert!(md_counters.includes_gpu_indirect_culling);
    assert_eq!(md_counters.submitted_triangles, None);

    // Sorted phase: 2 entities batched via batch_range 0..2 => 1 draw batch, 2 entities;
    // plus 1 indirect item => +1 indirect draw batch and includes_gpu_indirect_culling.
    let mut sorted = SortedRenderPhase::<Transparent3d>::default();
    sorted.add_transient(Transparent3d {
        sorting_info: TransparentSortingInfo3d::Sorted {
            mesh_center: Vec3::ZERO,
            depth_bias: 0.0,
        },
        entity: (e1, MainEntity::from(e1)),
        pipeline: CachedRenderPipelineId::INVALID,
        draw_function: DrawFunctionId(0),
        distance: 1.0,
        batch_range: 0..2,
        extra_index: PhaseItemExtraIndex::None,
        indexed: true,
    });
    sorted.add_transient(Transparent3d {
        sorting_info: TransparentSortingInfo3d::Sorted {
            mesh_center: Vec3::ZERO,
            depth_bias: 0.0,
        },
        entity: (e2, MainEntity::from(e2)),
        pipeline: CachedRenderPipelineId::INVALID,
        draw_function: DrawFunctionId(0),
        distance: 1.0,
        batch_range: 1..2,
        extra_index: PhaseItemExtraIndex::None,
        indexed: true,
    });
    sorted.add_transient(Transparent3d {
        sorting_info: TransparentSortingInfo3d::Sorted {
            mesh_center: Vec3::ZERO,
            depth_bias: 0.0,
        },
        entity: (e3, MainEntity::from(e3)),
        pipeline: CachedRenderPipelineId::INVALID,
        draw_function: DrawFunctionId(0),
        distance: 2.0,
        batch_range: 2..3,
        extra_index: PhaseItemExtraIndex::IndirectParametersIndex {
            range: 0..1,
            batch_set_index: None,
        },
        indexed: true,
    });
    let mut sorted_acc = PhaseSubmissionAccumulator::default();
    accumulate_sorted_phase(&sorted, false, None, None, &mut sorted_acc);
    let sorted_counters = sorted_acc.finish(7);
    assert_eq!(sorted_counters.submitted_draw_batches, 2);
    assert_eq!(sorted_counters.main_pass_draw_batches, 2);
    assert_eq!(sorted_counters.indirect_draw_batches, 1);
    assert_eq!(sorted_counters.submitted_render_entities, 3);
    assert!(sorted_counters.includes_gpu_indirect_culling);
    assert_eq!(sorted_counters.submitted_triangles, None);
}

#[test]
fn open_milestones_share_one_session_timing_origin() {
    use std::time::Duration;

    let origin = SessionTimingOrigin::default();
    std::thread::sleep(Duration::from_millis(20));

    let mut delivery = NativeDeliveryMetrics::with_origin(origin.instant());
    delivery.record_submitted(1, 1);

    let mut app = App::new();
    app.insert_resource(origin)
        .insert_resource(delivery)
        .insert_resource(RendererCounters::default())
        .insert_resource(usd_bevy::ProjectionStats {
            initial_projection_ms: Some(1.5),
            ..Default::default()
        })
        .init_resource::<Assets<Mesh>>()
        .add_systems(Last, collect_renderer_counters_system);

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::new(
            bevy::mesh::PrimitiveTopology::TriangleList,
            bevy::asset::RenderAssetUsages::MAIN_WORLD,
        ));
    app.world_mut().spawn(Mesh3d(mesh_handle));

    app.update();

    let counters = app.world().resource::<RendererCounters>();
    let first_visible = counters
        .first_visible_ms
        .expect("first_visible_ms recorded");
    let canonical_ready = counters
        .canonical_ready_ms
        .expect("canonical_ready_ms recorded");
    let presented_ack = counters
        .presented_ack_ms
        .expect("presented_ack_ms recorded");

    // All three milestones must be measured from the same 20ms-old session origin
    // rather than mixing ProjectionStats duration (~1.5ms) or first-Last-frame (~0ms).
    assert!(first_visible >= 15.0, "first_visible_ms={first_visible}");
    assert!(
        canonical_ready >= 15.0,
        "canonical_ready_ms={canonical_ready}"
    );
    assert!(presented_ack >= 15.0, "presented_ack_ms={presented_ack}");
    assert!(
        presented_ack <= first_visible + 1.0,
        "presented_ack_ms={presented_ack} vs first_visible_ms={first_visible}"
    );
}
