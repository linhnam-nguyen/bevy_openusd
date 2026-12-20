//! Diagnostic-only render-world receipts. A requested mode is not evidence.
use super::{CurrentAdmission, DeviceProof, Mode, RECIPE, SceneRevision};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::stage::StageInfo;
use bevy::core_pipeline::{
    core_3d::Opaque3d,
    prepass::{
        DeferredPrepass, DepthPrepass, MotionVectorPrepass, NormalPrepass, ViewPrepassTextures,
    },
    tonemapping::Tonemapping,
};
use bevy::ecs::system::NonSendMarker;
use bevy::pbr::{
    LateOcclusionDispatchWitness, PhasePreprocessBindGroups, PreparedCameraLighting,
    PreprocessBindGroups, PreprocessPipelines, RenderMaterialInstances, SkipGpuPreprocess,
    StandardMaterial,
};
use bevy::prelude::*;
use bevy::render::{
    MainWorld,
    camera::ExtractedCamera,
    occlusion_culling::OcclusionCulling,
    render_resource::PipelineCache,
    view::{ExtractedView, NoIndirectDrawing, ViewTarget},
};
use serde_json::{Value, json};
use std::any::TypeId;
use usd_bevy::{LiveStage, StageTime};

#[derive(Resource)]
pub(super) struct Run {
    id: String,
    comparison: String,
    build: String,
    scene: String,
    camera_path: String,
    transport: String,
    motion: String,
    requested: Mode,
    warmup: u64,
    measurement: u64,
}

/// The runner supplies provenance identities; they do not grant admission.
/// Incomplete provenance is allowed for visual debugging, not for benchmarks.
pub(super) fn configure(world: &mut World, requested: Mode) {
    if requested == Mode::Off {
        return;
    }
    let value = |name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let run = (|| {
        Some(Run {
            id: value("NEMETON_OCCLUSION_RUN_ID")?,
            comparison: value("NEMETON_OCCLUSION_COMPARISON_ID")?,
            build: value("NEMETON_OCCLUSION_BUILD_SHA256")?,
            scene: value("NEMETON_OCCLUSION_SCENE_SHA256")?,
            camera_path: value("NEMETON_OCCLUSION_CAMERA_PATH_SHA256")?,
            transport: value("NEMETON_OCCLUSION_TRANSPORT")?,
            motion: value("NEMETON_OCCLUSION_MOTION")?,
            warmup: value("NEMETON_OCCLUSION_WARMUP_FRAMES")?.parse().ok()?,
            measurement: value("NEMETON_OCCLUSION_MEASUREMENT_FRAMES")?
                .parse()
                .ok()?,
            requested,
        })
    })();
    if let Some(run) = run.filter(|run| {
        run.warmup > 0 && run.measurement > 0 && run.warmup.checked_add(run.measurement).is_some()
    }) {
        world.insert_resource(run);
        world.init_resource::<LateOcclusionDispatchWitness>();
    } else {
        warn!(
            "Occlusion trial has no complete run provenance; no benchmark receipts will be emitted"
        );
    }
}

pub(super) fn extract_trial(
    mut commands: Commands,
    run: Option<Res<Run>>,
    main: Res<MainWorld>,
    witness: Option<Res<LateOcclusionDispatchWitness>>,
    // LiveStage is non-send. Extraction runs on the main thread; never read it
    // from the asynchronous render schedule or move it into the render world.
    _main_thread: NonSendMarker,
) {
    if run.is_none() {
        return;
    }
    if let Some(witness) = witness {
        witness.clear();
    }
    let mut admission = main
        .get_resource::<CurrentAdmission>()
        .cloned()
        .unwrap_or_default();
    let current = || -> Option<(u64, SceneRevision)> {
        Some((
            main.get_resource::<StageInfo>()?.activation_generation,
            SceneRevision::capture(
                main.get_non_send::<LiveStage>()?,
                main.get_resource::<SceneAnchorIndex>()?,
                main.get_resource::<StageTime>()?,
            )?,
        ))
    };
    if let Some(entry) = admission.0.as_ref() {
        if current() != Some((entry.stage_generation, entry.scene_revision)) {
            admission.0 = None;
        }
    }
    // Only copy an admission whose existing scene tokens survived extraction.
    // Replacing with None is intentional: never retain the previous receipt.
    commands.insert_resource(admission);
}

fn scene_revision_json(revision: SceneRevision) -> Value {
    json!({
        "session": revision.stage_identity.0,
        "stage": revision.stage_identity.1,
        "authoring": revision.authoring,
        "drained": revision.drained,
        "visual_context": format!("{:?}", revision.visual_context),
        "index": revision.index,
        "resident_binding": revision.resident_binding,
        "stage_time_bits": revision.stage_time_bits,
    })
}

/// Check actual prepared bindings, not the presence of requested components
/// alone. The receipt is written after the render schedule has encoded work.
fn prepared_mode(
    depth: bool,
    occlusion: bool,
    depth_texture: bool,
    groups: Option<&PhasePreprocessBindGroups>,
    pipelines: &PreprocessPipelines,
    cache: &PipelineCache,
    encoded: bool,
) -> Option<Mode> {
    let ready = |id: Option<_>| id.is_some_and(|id| cache.get_compute_pipeline(id).is_some());
    if depth != depth_texture || (occlusion && !depth) {
        return None;
    }
    match (occlusion, groups) {
        (
            true,
            Some(PhasePreprocessBindGroups::IndirectOcclusionCulling {
                early_indexed,
                early_non_indexed,
                late_indexed,
                late_non_indexed,
            }),
        ) if encoded
            && (early_indexed.is_some() && late_indexed.is_some()
                || early_non_indexed.is_some() && late_non_indexed.is_some())
            && ready(pipelines.early_gpu_occlusion_culling_preprocess.pipeline_id)
            && ready(pipelines.late_gpu_occlusion_culling_preprocess.pipeline_id) =>
        {
            Some(Mode::Candidate)
        }
        (
            false,
            Some(PhasePreprocessBindGroups::IndirectFrustumCulling {
                indexed,
                non_indexed,
            }),
        ) if !encoded
            && (indexed.is_some() || non_indexed.is_some())
            && ready(pipelines.gpu_frustum_culling_preprocess.pipeline_id) =>
        {
            Some(if depth { Mode::Depth } else { Mode::Baseline })
        }
        _ => None,
    }
}

pub(super) const WITNESS_UNAVAILABLE_REASON: &str = "late occlusion dispatch witness unavailable";

// Keep the witness observation and extracted render-world flags, bind groups,
// and pipeline resources explicit here rather than introducing a single-use
// parameter wrapper solely for Clippy's argument-count lint.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_prepared_mode(
    witness_observation: Option<bool>,
    requested: Mode,
    admitted: Mode,
    depth: bool,
    occlusion: bool,
    depth_texture: bool,
    groups: Option<&PhasePreprocessBindGroups>,
    pipelines: Option<&PreprocessPipelines>,
    cache: Option<&PipelineCache>,
) -> (Option<Mode>, &'static str) {
    let Some(encoded) = witness_observation else {
        return (None, WITNESS_UNAVAILABLE_REASON);
    };
    let actual = pipelines.zip(cache).and_then(|(pipelines, cache)| {
        prepared_mode(
            depth,
            occlusion,
            depth_texture,
            groups,
            pipelines,
            cache,
            encoded,
        )
    });
    let reason = if actual == Some(requested) && actual == Some(admitted) {
        ""
    } else {
        "requested mode does not match the actual prepared/encoded mode"
    };
    (actual, reason)
}

/// Each render frame gets a receipt even on fallback, with explicit invalidity.
/// The separate timing capture must correlate to this same frame ID and include
/// actual GPU timestamps/pass evidence; command encoding is not GPU completion.
pub(super) fn record_prepared_frame(
    run: Option<Res<Run>>,
    admission: Option<Res<CurrentAdmission>>,
    proof: Res<DeviceProof>,
    prepared_lighting: Option<Res<PreparedCameraLighting>>,
    witness: Option<Res<LateOcclusionDispatchWitness>>,
    pipelines: Option<Res<PreprocessPipelines>>,
    cache: Option<Res<PipelineCache>>,
    render_materials: Option<Res<RenderMaterialInstances>>,
    views: Query<
        (
            Entity,
            &ExtractedView,
            &ExtractedCamera,
            Option<&ViewTarget>,
            Option<&Msaa>,
            Option<&Tonemapping>,
            Has<DepthPrepass>,
            Has<OcclusionCulling>,
            Option<&ViewPrepassTextures>,
            Option<&PreprocessBindGroups>,
            (
                Has<NoIndirectDrawing>,
                Has<SkipGpuPreprocess>,
                Has<DeferredPrepass>,
                Has<NormalPrepass>,
                Has<MotionVectorPrepass>,
            ),
        ),
        With<Camera3d>,
    >,
    mut frame: Local<u64>,
    mut run_scene: Local<Option<SceneRevision>>,
    mut scene_changed: Local<bool>,
) {
    let Some(run) = run else {
        return;
    };
    if *frame >= run.warmup + run.measurement {
        return;
    }
    *frame += 1;
    let mut actual = None;
    let mut effective = Value::Null;
    let mut camera_signature = Value::Null;
    let mut reason =
        "main-world admission missing, scene revision changed, or render-world view mismatch";
    let mut encoded = false;
    if let Some(entry) = admission
        .as_ref()
        .and_then(|admission| admission.0.as_ref())
    {
        if let Ok((
            entity,
            view,
            camera,
            target,
            msaa,
            tonemapping,
            depth,
            occlusion,
            textures,
            bind_groups,
            (direct, skip, deferred, normals, motion),
        )) = views.single()
        {
            let witness_observation = witness
                .as_ref()
                .and_then(|witness| witness.was_encoded(&view.retained_view_entity));
            encoded = witness_observation.unwrap_or(false);
            let orthographic = view.clip_from_view.w_axis.w == 1.0;
            let lighting = prepared_lighting
                .as_ref()
                .is_some_and(|lighting| lighting.admitted_for(entity));
            let dimensions = camera.physical_viewport_size;
            // Cross-check actual extracted material route identities. Main-world
            // standard bindings alone cannot certify the renderer configuration.
            let standard_routes = render_materials.as_ref().is_some_and(|materials| {
                !materials.instances.is_empty()
                    && materials.instances.values().all(|instance| {
                        instance.asset_id.type_id() == TypeId::of::<StandardMaterial>()
                    })
            });
            camera_signature = json!({
                "view": format!("{:?}", view.world_from_view),
                "projection": view.clip_from_view.to_cols_array(),
            });
            effective = json!({
                "recipe": RECIPE,
                "device": proof.fingerprint.as_deref(),
                "extent": dimensions.map(|size| [size.x, size.y]),
                "target_extent": camera.physical_target_size.map(|size| [size.x, size.y]),
                "orthographic": orthographic,
                "hdr": camera.hdr,
                "format": target.map(|target| format!("{:?}", target.main_texture_format())),
                "msaa": msaa.map(|msaa| msaa.samples()),
                "tonemapping": format!("{tonemapping:?}"),
                "exposure": camera.exposure,
                "shadows_requested": entry.shadows,
                "camera_relative_prepared": lighting,
                "standard_material_routes": standard_routes,
            });
            if witness_observation.is_none() {
                reason = WITNESS_UNAVAILABLE_REASON;
            } else {
                reason = "render-world capability, lighting or pipeline changed";
                if entry.camera == view.retained_view_entity.main_entity.id()
                    && entry.device_epoch == proof.epoch
                    && entry.device_fingerprint.as_str()
                        == proof.fingerprint.as_deref().unwrap_or("")
                    && proof.culling
                    && prepared_lighting.is_some()
                    && standard_routes
                    && target.is_some()
                    && matches!(msaa, Some(Msaa::Off))
                    && dimensions == Some(entry.extent)
                    && orthographic == entry.orthographic
                    && lighting == entry.camera_relative
                    && !direct
                    && !skip
                    && !deferred
                    && !normals
                    && !motion
                {
                    (actual, reason) = resolve_prepared_mode(
                        witness_observation,
                        run.requested,
                        entry.mode,
                        depth,
                        occlusion,
                        textures.is_some_and(|textures| textures.depth.is_some()),
                        bind_groups.and_then(|groups| groups.get(&TypeId::of::<Opaque3d>())),
                        pipelines.as_deref(),
                        cache.as_deref(),
                    );
                }
            }
        }
    }
    let scene_revision = admission
        .as_ref()
        .and_then(|admission| admission.0.as_ref())
        .map(|entry| entry.scene_revision);
    if let Some(revision) = scene_revision {
        match run_scene.as_ref() {
            None => *run_scene = Some(revision),
            Some(expected) if *expected != revision => *scene_changed = true,
            _ => {}
        }
    }
    if *scene_changed || (*frame > run.warmup && scene_revision.is_none()) {
        reason = "scene content or projection revision changed or unavailable after admission";
    }
    let valid = reason.is_empty();
    info!(
        "NEMETON_OCCLUSION_RECEIPT {}",
        json!({
            "schema": 3, "run_id": run.id, "comparison_id": run.comparison,
            "build_sha256": run.build, "scene_sha256": run.scene, "camera_path_sha256": run.camera_path,
            "transport": run.transport, "motion": run.motion, "frame": *frame,
            "planned_warmup_frames": run.warmup, "planned_measurement_frames": run.measurement,
            "phase": if *frame <= run.warmup { "warmup" } else { "measurement" },
            "requested_mode": run.requested.name(), "actual_mode": actual.map(Mode::name),
            "valid": valid, "reason": reason, "effective_pipeline": effective,
            "camera_signature": camera_signature, "device_epoch": proof.epoch,
            "stage_generation": admission.as_ref().and_then(|admission| admission.0.as_ref()).map(|entry| entry.stage_generation),
            "scene_revision": scene_revision.map(scene_revision_json),
            "late_opaque_dispatch_encoded": encoded,
        })
    );
}
