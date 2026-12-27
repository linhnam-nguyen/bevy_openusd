//! Full-stack headless viewport runtime qualification baseline and cross-subsystem
//! regression tests.
//!
//! Exercises production viewport composition (`configure_generic_viewport_core`),
//! standalone render-mesh cache publication and `ProjectionSeed` hydration,
//! representative camera navigation, selection and hierarchy traversal,
//! `ResidencyAuthority` memory accounting, fixed vs adaptive bottleneck-directed
//! quality governance, presentation mode comparisons (Shaded vs Feature Edges vs
//! Wireframe), render-only geometry derivatives, shared edge caching with
//! grouped-outline fallback, and consumer-gated GPU timestamp / counter
//! provenance. Optionally writes a structured JSON report when
//! `USDHUB_RUNTIME_BASELINE_OUT` is set.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use bevy::asset::{AssetApp, AssetPlugin, Assets, RenderAssetUsages};
use bevy::camera::visibility::{ViewVisibility, VisibilityPlugin};
use bevy::camera::{
    Camera, Camera3d, CameraProjectionPlugin, PerspectiveProjection, Projection, RenderTargetInfo,
};
use bevy::gizmos::GizmoPlugin;
use bevy::image::Image;
use bevy::input::InputPlugin;
use bevy::mesh::{Indices, Mesh, Mesh3d, PrimitiveTopology, VertexAttributeValues};
use bevy::pbr::wireframe::WireframeConfig;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::{
    AlphaMode, App, ClearColor, Entity, First, GlobalTransform, IntoScheduleConfigs, Last,
    MinimalPlugins, ResMut, Resource, Transform, UVec2, Update, Vec2, Vec3, Visibility, With,
};
use bevy::shader::Shader;
use bevy::transform::TransformPlugin;
use bevy_glacial::prelude::{GizmoOptions, GroundGrid};
use serde::Serialize;
use tempfile::TempDir;
use usd_bevy::route::cache::ProjectionCache;
use usd_bevy::route::material::{UsdMaterialCache, UsdTextureCache};
use usd_bevy::{FallbackMaterialColor, PathStore, PrimEntities, ProjectionSeed, UsdPrimRef};
use usd_model::{BlobId, HashDigest};
use usd_project::SceneId;
use viewport_protocol::{
    PointerButtons, QualityFloor, QualityPolicy, RendererConfiguration, SceneAnchor,
};

use crate::api::ViewportEventOutbox;
use crate::app::composition::{GenericViewportConfig, configure_generic_viewport_core};
use crate::cache::StandaloneCacheStore;
use crate::cache::generic::{
    ActiveStandaloneCacheHandle, StandaloneCacheProviderResource, default_standalone_recipe_digest,
};
use crate::cache::render_derivative::{
    AppliedRenderDerivative, MAX_IN_MEMORY_DERIVATIVE_BYTES, OverdrawMode, RenderDerivativeIndex,
    RenderDerivativePolicy, SurfaceTriangleOrderEligibility, apply_render_derivative_policy,
};
use crate::diagnostics::performance::counters::{
    CounterMeasurementStatus, RendererCounters, collect_renderer_counters_system,
    install_render_telemetry, start_frame_timing_system,
};
use crate::diagnostics::performance::gpu_timestamps::{
    GpuTimestampBridge, GpuTimestampCollector, GpuTimingAvailability, GpuTimingCollectionState,
    GpuTimingSnapshot, GpuTimingUnavailableReason, install as install_gpu_timestamps,
};
use crate::viewport::navigation::camera::{
    ArcballCamera, ArcballCameraSet, CameraMount, FlyTo, apply_rig,
};
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::selection::{
    SelectedRenderableProjection, SelectedTargets, SelectionBaseMaterial,
};
use crate::viewport::presentation::{
    DisplayToggles, EdgeOverlayStats, OverlaysPlugin, ViewerSettingsState,
};
use crate::viewport::rendering::governor::{
    AdaptiveQualityDirectives, BottleneckKind, FrameSampleCondition, GovernorFrameSample,
    GovernorStepOutcome, ResolutionSamplingAdaptation, ViewQualityGovernor,
};
use crate::viewport::rendering::residency::{
    PayloadResidencyState, ResidencyAuthority, ResidencyBudgets, ResidencyReason, ScenePayloadKey,
};
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, SceneAnchorIndex, SectionClipMaterial, refresh_scene_anchor_index,
    register_scene_index_observers,
};
use crate::viewport::stage::{Spawned, StageInfo};

const WARMUP_SAMPLES: usize = 3;
const ACTIVATION_MEASURED_SAMPLES: usize = 20;
const NAVIGATION_MEASURED_FRAMES: usize = 28;
const SELECTION_MEASURED_ITERATIONS: usize = 24;
const PRESENTATION_MEASURED_FRAMES: usize = 20;

/// Deterministic 2x2 RGBA PNG used to exercise `UsdTextureCache` decoding and reuse.
const CONCRETE_ALBEDO_PNG: [u8; 79] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0,
    0, 0, 114, 182, 13, 36, 0, 0, 0, 22, 73, 68, 65, 84, 120, 156, 99, 104, 104, 104, 248, 63, 97,
    194, 132, 255, 12, 32, 2, 196, 1, 0, 90, 132, 10, 93, 88, 50, 166, 103, 0, 0, 0, 0, 73, 69, 78,
    68, 174, 66, 96, 130,
];

#[derive(Debug, Clone, PartialEq, Serialize)]
struct PercentileSummary {
    sample_count: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CacheCounterSummary {
    lookups: u64,
    hits: u64,
    misses: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct ColdVsWarmActivationSummary {
    cold_latency: PercentileSummary,
    warm_latency: PercentileSummary,
    p50_speedup_ratio: f64,
    cached_mesh_entries: usize,
    unique_nmsh_blobs_on_disk: usize,
    nmsh_logical_transfer_bytes: u64,
    nmsh_deduplicated_disk_bytes: u64,
    warm_hydrated_from_cache: bool,
    warm_pending_seed_meshes_after_activation: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct MemoryAndCacheTelemetry {
    prim_count: usize,
    mesh_entity_count: usize,
    unique_mesh_assets: usize,
    estimated_mesh_cpu_bytes: u64,
    projection_cache: CacheCounterSummary,
    material_cache: CacheCounterSummary,
    opaque_materials: usize,
    transparent_materials: usize,
    texture_cache: CacheCounterSummary,
    texture_decode_calls: u64,
    texture_load_failures: u64,
    residency_accounted_cpu_bytes: u64,
    residency_accounted_gpu_bytes: u64,
    nmsh_logical_transfer_bytes: u64,
    nmsh_deduplicated_disk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct CameraNavigationSummary {
    cpu_frame_latency: PercentileSummary,
    orbit_frames: usize,
    pan_frames: usize,
    zoom_frames: usize,
    fly_to_frames: usize,
    orbit_yaw_delta_rad: f32,
    pan_focus_delta_m: f32,
    zoom_distance_delta_m: f32,
    fly_to_focus_delta_m: f32,
    gpu_timing: GpuTimingSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct SelectionHierarchySummary {
    operation_latency: PercentileSummary,
    published_hierarchy_prims: u32,
    resolved_targets: usize,
    feature_edges_active: bool,
    pinned_overlay_segments: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct GovernorScenarioComparisonRow {
    scenario: &'static str,
    bottleneck: &'static str,
    fixed_edge_budget_scale: f32,
    adaptive_edge_budget_scale: f32,
    fixed_lod_threshold_scale: f32,
    adaptive_lod_threshold_scale: f32,
    fixed_shadow_cascade_cap: usize,
    adaptive_shadow_cascade_cap: usize,
    fixed_shadow_map_size_scale: f32,
    adaptive_shadow_map_size_scale: f32,
    fixed_upload_budget_scale: f32,
    adaptive_upload_budget_scale: f32,
    resolution_sampling_retained_fixed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct PresentationModeRow {
    mode_label: &'static str,
    cpu_frame_latency: PercentileSummary,
    edge_enabled: bool,
    feature_edges_active: bool,
    cached_edge_meshes: u64,
    edge_mesh_builds: u64,
    total_segments: u64,
    grouped_outline_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RuntimeQualificationBaselineReport {
    schema: &'static str,
    build_profile: &'static str,
    canonical_files_verified: usize,
    cold_vs_warm_activation: ColdVsWarmActivationSummary,
    memory_and_cache: MemoryAndCacheTelemetry,
    camera_navigation: CameraNavigationSummary,
    selection_and_hierarchy: SelectionHierarchySummary,
    governor_fixed_vs_adaptive: Vec<GovernorScenarioComparisonRow>,
    presentation_modes: Vec<PresentationModeRow>,
}

#[derive(Resource, Default, Clone, Copy)]
struct PendingNavigationInput {
    active: bool,
    focused: bool,
    viewport_size: Vec2,
    buttons: PointerButtons,
    pointer_delta: Vec2,
    wheel_delta: Vec2,
}

fn inject_navigation_input(
    mut pending: ResMut<PendingNavigationInput>,
    mut input: ResMut<ViewportNavigationInput>,
) {
    if !pending.active {
        return;
    }
    input.focused = pending.focused;
    if pending.viewport_size.x > 0.0 && pending.viewport_size.y > 0.0 {
        input.viewport_size = pending.viewport_size;
    }
    input.record_button_state(pending.buttons);
    input.pointer_delta = pending.pointer_delta;
    input.wheel_delta = pending.wheel_delta;
    pending.pointer_delta = Vec2::ZERO;
    pending.wheel_delta = Vec2::ZERO;
}

fn nearest_rank_percentile(samples: &[f64], pct: f64) -> Option<f64> {
    let mut finite: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .collect();
    if finite.is_empty() || !pct.is_finite() || pct <= 0.0 || pct > 100.0 {
        return None;
    }
    finite.sort_by(f64::total_cmp);
    let rank = ((pct / 100.0) * finite.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(finite.len() - 1);
    Some(finite[index])
}

fn summarize_nearest_rank(samples: &[f64]) -> Option<PercentileSummary> {
    let mut finite: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .collect();
    if finite.is_empty() {
        return None;
    }
    finite.sort_by(f64::total_cmp);
    Some(PercentileSummary {
        sample_count: finite.len(),
        min_ms: finite[0],
        p50_ms: nearest_rank_percentile(&finite, 50.0)?,
        p95_ms: nearest_rank_percentile(&finite, 95.0)?,
        p99_ms: nearest_rank_percentile(&finite, 99.0)?,
        max_ms: finite[finite.len() - 1],
    })
}

fn mesh_cpu_bytes(mesh: &Mesh) -> u64 {
    let attribute_bytes: u64 = mesh
        .attributes()
        .map(|(_, values)| values.get_bytes().len() as u64)
        .sum();
    let index_bytes: u64 = match mesh.indices() {
        Some(Indices::U16(values)) => (values.len() * mem::size_of::<u16>()) as u64,
        Some(Indices::U32(values)) => (values.len() * mem::size_of::<u32>()) as u64,
        None => 0,
    };
    attribute_bytes.saturating_add(index_bytes)
}

fn total_mesh_assets_cpu_bytes(meshes: &Assets<Mesh>) -> u64 {
    meshes.iter().map(|(_, mesh)| mesh_cpu_bytes(mesh)).sum()
}

fn append_flanged_column_mesh_fields(
    out: &mut String,
    indent: &str,
    width: f32,
    height: f32,
    depth: f32,
) {
    let hw = width * 0.5;
    let hd = depth * 0.5;
    let sw = width * 0.32;
    let sd = depth * 0.32;
    let flange_h = (height * 0.12).min(0.35);
    let shaft_top = height - flange_h;

    let boxes: [([f32; 3], [f32; 3]); 3] = [
        ([-hw, 0.0, -hd], [hw, flange_h, hd]),
        ([-sw, flange_h, -sd], [sw, shaft_top, sd]),
        ([-hw, shaft_top, -hd], [hw, height, hd]),
    ];

    let mut points = Vec::with_capacity(24);
    let mut face_counts = Vec::with_capacity(18);
    let mut face_indices = Vec::with_capacity(72);

    for (box_idx, (min, max)) in boxes.into_iter().enumerate() {
        let base = (box_idx * 8) as i32;
        points.extend_from_slice(&[
            [min[0], min[1], min[2]],
            [max[0], min[1], min[2]],
            [max[0], max[1], min[2]],
            [min[0], max[1], min[2]],
            [min[0], min[1], max[2]],
            [max[0], min[1], max[2]],
            [max[0], max[1], max[2]],
            [min[0], max[1], max[2]],
        ]);
        let faces: [[i32; 4]; 6] = [
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [0, 1, 5, 4],
            [2, 3, 7, 6],
            [1, 2, 6, 5],
            [0, 4, 7, 3],
        ];
        for face in faces {
            face_counts.push(4);
            for corner in face {
                face_indices.push(base + corner);
            }
        }
    }

    let _ = write!(out, "{indent}int[] faceVertexCounts = [");
    for (idx, count) in face_counts.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{count}");
    }
    out.push_str("]\n");

    let _ = write!(out, "{indent}int[] faceVertexIndices = [");
    for (idx, vertex) in face_indices.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{vertex}");
    }
    out.push_str("]\n");

    let _ = write!(out, "{indent}point3f[] points = [");
    for (idx, [px, py, pz]) in points.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "({px:.4}, {py:.4}, {pz:.4})");
    }
    out.push_str("]\n");
}

fn append_box_mesh_fields(out: &mut String, indent: &str, width: f32, height: f32, depth: f32) {
    let hw = width * 0.5;
    let hd = depth * 0.5;
    let _ = writeln!(out, "{indent}int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]");
    let _ = writeln!(
        out,
        "{indent}int[] faceVertexIndices = [0, 3, 2, 1, 4, 5, 6, 7, 0, 1, 5, 4, 2, 3, 7, 6, 1, 2, 6, 5, 0, 4, 7, 3]"
    );
    let _ = writeln!(
        out,
        "{indent}point3f[] points = [({nhw:.4}, 0.0000, {nhd:.4}), ({hw:.4}, 0.0000, {nhd:.4}), ({hw:.4}, {height:.4}, {nhd:.4}), ({nhw:.4}, {height:.4}, {nhd:.4}), ({nhw:.4}, 0.0000, {hd:.4}), ({hw:.4}, 0.0000, {hd:.4}), ({hw:.4}, {height:.4}, {hd:.4}), ({nhw:.4}, {height:.4}, {hd:.4})]",
        nhw = -hw,
        nhd = -hd,
    );
}

fn write_composed_bim_scene(dir: &Path) -> Result<PathBuf> {
    let textures_dir = dir.join("textures");
    fs::create_dir_all(&textures_dir)?;
    let albedo_path = textures_dir.join("concrete_albedo.png");
    fs::write(&albedo_path, CONCRETE_ALBEDO_PNG)?;
    let albedo_usd_path = albedo_path.to_string_lossy().replace('\\', "/");

    let materials_usda = format!(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\n\
         def Xform \"World\" {{\n\
         \x20   def Scope \"Materials\" {{\n\
         \x20       def Material \"ConcreteSlab\" {{\n\
         \x20           token outputs:surface.connect = </World/Materials/ConcreteSlab/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {{\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor.connect = </World/Materials/ConcreteSlab/Albedo.outputs:rgb>\n\
         \x20               float inputs:roughness = 0.82\n\
         \x20               token outputs:surface\n\
         \x20           }}\n\
         \x20           def Shader \"Albedo\" {{\n\
         \x20               uniform token info:id = \"UsdUVTexture\"\n\
         \x20               asset inputs:file = @{albedo_usd_path}@\n\
         \x20               token outputs:rgb\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20       def Material \"ExteriorCladding\" {{\n\
         \x20           token outputs:surface.connect = </World/Materials/ExteriorCladding/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {{\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor.connect = </World/Materials/ExteriorCladding/Albedo.outputs:rgb>\n\
         \x20               float inputs:roughness = 0.65\n\
         \x20               token outputs:surface\n\
         \x20           }}\n\
         \x20           def Shader \"Albedo\" {{\n\
         \x20               uniform token info:id = \"UsdUVTexture\"\n\
         \x20               asset inputs:file = @{albedo_usd_path}@\n\
         \x20               token outputs:rgb\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20       def Material \"StructuralSteel\" {{\n\
         \x20           token outputs:surface.connect = </World/Materials/StructuralSteel/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {{\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor = (0.32, 0.36, 0.42)\n\
         \x20               float inputs:metallic = 0.8\n\
         \x20               float inputs:roughness = 0.32\n\
         \x20               token outputs:surface\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20       def Material \"CurtainWallGlass\" {{\n\
         \x20           token outputs:surface.connect = </World/Materials/CurtainWallGlass/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {{\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor = (0.55, 0.78, 0.90)\n\
         \x20               float inputs:opacity = 0.35\n\
         \x20               float inputs:roughness = 0.08\n\
         \x20               token outputs:surface\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20       def Material \"DoorTimber\" {{\n\
         \x20           token outputs:surface.connect = </World/Materials/DoorTimber/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {{\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor = (0.52, 0.36, 0.22)\n\
         \x20               float inputs:roughness = 0.55\n\
         \x20               token outputs:surface\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20   }}\n\
         }}\n"
    );
    fs::write(dir.join("materials_lib.usda"), materials_usda)?;

    let mut components = String::from(
        "#usda 1.0\n(\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\n\
         def Mesh \"StandardColumn\" {\n",
    );
    append_flanged_column_mesh_fields(&mut components, "    ", 0.45, 3.4, 0.45);
    components.push_str("}\n\ndef Mesh \"StandardMullion\" {\n");
    append_box_mesh_fields(&mut components, "    ", 0.12, 3.2, 0.16);
    components.push_str("}\n\ndef Mesh \"GlazingPanel\" {\n");
    append_box_mesh_fields(&mut components, "    ", 2.2, 3.0, 0.04);
    components.push_str("}\n\ndef Mesh \"StandardDoor\" {\n");
    append_box_mesh_fields(&mut components, "    ", 0.95, 2.2, 0.08);
    components.push_str("}\n");
    fs::write(dir.join("components_lib.usda"), components)?;

    let mut structure = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\n\
         def Xform \"World\" {\n\
         \x20   def Xform \"Building\" {\n",
    );

    let storeys = 4usize;
    let storey_height = 3.6_f64;
    let mut element_seq = 1000usize;

    for storey in 0..storeys {
        let level_y = storey as f64 * storey_height;
        let level_num = storey + 1;
        let _ = writeln!(
            structure,
            "        def Xform \"Level_{level_num:02}\" {{\n\
             \x20           double3 xformOp:translate = (0.0, {level_y:.3}, 0.0)\n\
             \x20           uniform token[] xformOpOrder = [\"xformOp:translate\"]"
        );

        element_seq += 1;
        let slab_w = 24.0 + storey as f32 * 0.25;
        let slab_d = 24.0 + storey as f32 * 0.15;
        let _ = writeln!(
            structure,
            "            def Mesh \"FloorSlab_L{level_num:02}\" (\n\
             \x20               prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
             \x20           ) {{\n\
             \x20               rel material:binding = </World/Materials/ConcreteSlab>\n\
             \x20               custom string BIM:Instance:ElementId = \"BIM-SLAB-{element_seq}\"\n\
             \x20               custom string BIM:Instance:Category = \"Floors\"\n\
             \x20               custom string BIM:Type:Name = \"CastInPlaceConcrete_250mm\""
        );
        append_box_mesh_fields(&mut structure, "                ", slab_w, 0.25, slab_d);
        structure.push_str("            }\n");

        let wall_specs = [
            ("Wall_North", 0.0, -12.0, 24.0 + storey as f32 * 0.12, 0.30),
            ("Wall_South", 0.0, 12.0, 24.0 + storey as f32 * 0.18, 0.30),
            ("Wall_East", 12.0, 0.0, 0.30, 23.4 + storey as f32 * 0.14),
            ("Wall_West", -12.0, 0.0, 0.30, 23.4 + storey as f32 * 0.20),
        ];
        for (wall_name, wx, wz, ww, wd) in wall_specs {
            element_seq += 1;
            let _ = writeln!(
                structure,
                "            def Mesh \"{wall_name}_L{level_num:02}\" (\n\
                 \x20               prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
                 \x20           ) {{\n\
                 \x20               rel material:binding = </World/Materials/ExteriorCladding>\n\
                 \x20               double3 xformOp:translate = ({wx:.3}, 0.25, {wz:.3})\n\
                 \x20               uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                 \x20               custom string BIM:Instance:ElementId = \"BIM-WALL-{element_seq}\"\n\
                 \x20               custom string BIM:Instance:Category = \"Walls\"\n\
                 \x20               custom string BIM:Type:Name = \"ExteriorPrecast_300mm\""
            );
            append_box_mesh_fields(&mut structure, "                ", ww, 3.35, wd);
            structure.push_str("            }\n");
        }

        for r in 0..5usize {
            for c in 0..5usize {
                element_seq += 1;
                let cx = -10.0 + c as f64 * 5.0;
                let cz = -10.0 + r as f64 * 5.0;
                let _ = writeln!(
                    structure,
                    "            def Mesh \"Column_{r}_{c}_L{level_num:02}\" (\n\
                     \x20               prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
                     \x20               prepend references = @./components_lib.usda@</StandardColumn>\n\
                     \x20           ) {{\n\
                     \x20               rel material:binding = </World/Materials/StructuralSteel>\n\
                     \x20               double3 xformOp:translate = ({cx:.3}, 0.25, {cz:.3})\n\
                     \x20               uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                     \x20               custom string BIM:Instance:ElementId = \"BIM-COL-{element_seq}\"\n\
                     \x20               custom string BIM:Instance:Category = \"Structural Columns\"\n\
                     \x20               custom string BIM:Type:Name = \"W310x97_FlangedColumn\"\n\
                     \x20           }}"
                );
            }
        }

        for idx in 0..16usize {
            element_seq += 1;
            let mx = -11.25 + idx as f64 * 1.5;
            let _ = writeln!(
                structure,
                "            def Mesh \"Mullion_{idx:02}_L{level_num:02}\" (\n\
                 \x20               prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
                 \x20               prepend references = @./components_lib.usda@</StandardMullion>\n\
                 \x20           ) {{\n\
                 \x20               rel material:binding = </World/Materials/StructuralSteel>\n\
                 \x20               double3 xformOp:translate = ({mx:.3}, 0.25, 11.75)\n\
                 \x20               uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                 \x20               custom string BIM:Instance:ElementId = \"BIM-MUL-{element_seq}\"\n\
                 \x20               custom string BIM:Instance:Category = \"Curtain Wall Mullions\"\n\
                 \x20               custom string BIM:Type:Name = \"AlumMullion_120x160\"\n\
                 \x20           }}"
            );
        }

        for idx in 0..16usize {
            element_seq += 1;
            let gx = -11.25 + idx as f64 * 1.5;
            let _ = writeln!(
                structure,
                "            def Mesh \"Glazing_{idx:02}_L{level_num:02}\" (\n\
                 \x20               prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
                 \x20               prepend references = @./components_lib.usda@</GlazingPanel>\n\
                 \x20           ) {{\n\
                 \x20               rel material:binding = </World/Materials/CurtainWallGlass>\n\
                 \x20               double3 xformOp:translate = ({gx:.3}, 0.35, 11.82)\n\
                 \x20               uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                 \x20               custom string BIM:Instance:ElementId = \"BIM-GLZ-{element_seq}\"\n\
                 \x20               custom string BIM:Instance:Category = \"Curtain Panels\"\n\
                 \x20               custom string BIM:Type:Name = \"DoubleGlazed_LowE\"\n\
                 \x20           }}"
            );
        }

        for idx in 0..8usize {
            element_seq += 1;
            let dx = -8.75 + idx as f64 * 2.5;
            let _ = writeln!(
                structure,
                "            def Mesh \"Door_{idx:02}_L{level_num:02}\" (\n\
                 \x20               prepend apiSchemas = [\"MaterialBindingAPI\"]\n\
                 \x20               prepend references = @./components_lib.usda@</StandardDoor>\n\
                 \x20           ) {{\n\
                 \x20               rel material:binding = </World/Materials/DoorTimber>\n\
                 \x20               double3 xformOp:translate = ({dx:.3}, 0.25, 0.0)\n\
                 \x20               uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                 \x20               custom string BIM:Instance:ElementId = \"BIM-DOOR-{element_seq}\"\n\
                 \x20               custom string BIM:Instance:Category = \"Doors\"\n\
                 \x20               custom string BIM:Type:Name = \"SingleFlushTimber_950x2200\"\n\
                 \x20           }}"
            );
        }

        structure.push_str("        }\n");
    }

    structure.push_str("    }\n}\n");
    fs::write(dir.join("structure_layer.usda"), structure)?;

    let root_usda = "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n    subLayers = [\n        @./materials_lib.usda@,\n        @./structure_layer.usda@\n    ]\n)\n";
    let root_path = dir.join("root_bim.usda");
    fs::write(&root_path, root_usda)?;
    Ok(root_path)
}

fn snapshot_directory_digests(root: &Path) -> Result<BTreeMap<PathBuf, blake3::Hash>> {
    let mut digests = BTreeMap::new();
    collect_directory_digests(root, root, &mut digests)?;
    Ok(digests)
}

fn collect_directory_digests(
    base: &Path,
    current: &Path,
    out: &mut BTreeMap<PathBuf, blake3::Hash>,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(current)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_directory_digests(base, &path, out)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
            let bytes = fs::read(&path)?;
            out.insert(rel, blake3::hash(&bytes));
        }
    }
    Ok(())
}

fn minimal_standalone_viewport_app(
    asset_name: &str,
    asset_root: &Path,
    store: &StandaloneCacheStore,
) -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, InputPlugin, AssetPlugin::default()));
    app.init_resource::<Assets<Shader>>();
    app.init_resource::<Assets<Mesh>>();
    app.init_resource::<Assets<Image>>();
    app.init_resource::<Assets<StandardMaterial>>();
    app.init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();
    app.init_resource::<Assets<SectionClipMaterial>>();

    let config = GenericViewportConfig {
        asset_path: asset_name.to_owned(),
        asset_root: asset_root.to_path_buf(),
        fps: 60,
        benchmark_mesh_profile: false,
        skip_initial_stage_load: false,
    };
    configure_generic_viewport_core(&mut app, &config);
    app.insert_resource(StandaloneCacheProviderResource {
        store: store.clone(),
        recipe_digest: default_standalone_recipe_digest(),
    });
    app
}

fn run_until_standalone_cache_ready(app: &mut App) -> Result<ActiveStandaloneCacheHandle> {
    for _ in 0..16 {
        app.update();
        let ready = app.world().contains_resource::<ActiveStandaloneCacheHandle>()
            && app
                .world()
                .get_resource::<Spawned>()
                .is_some_and(|spawned| spawned.0)
            && app.world().resource::<ProjectionSeed>().pending_meshes() == 0;
        if ready {
            return Ok(app
                .world()
                .resource::<ActiveStandaloneCacheHandle>()
                .clone());
        }
    }
    anyhow::bail!("standalone viewport did not settle and publish/hydrate cache within 16 ticks");
}

fn count_directory_bytes(root: &Path) -> Result<(usize, u64)> {
    let mut count = 0usize;
    let mut bytes = 0u64;
    if !root.exists() {
        return Ok((0, 0));
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                count += 1;
                bytes = bytes.saturating_add(fs::metadata(&path)?.len());
            }
        }
    }
    Ok((count, bytes))
}

/// Builds a corrugated egg-crate mesh whose interior edges all form sharp
/// dihedral creases (> 45 degrees), yielding ~5,100 feature-edge segments and
/// ~7,600 wireframe segments from a single reusable `Mesh` asset.
fn build_corrugated_panel_mesh(grid_side: usize) -> Mesh {
    let verts_per_row = grid_side + 1;
    let mut positions = Vec::with_capacity(verts_per_row * verts_per_row);
    for row in 0..verts_per_row {
        for col in 0..verts_per_row {
            let x = col as f32 * 0.08;
            let y = row as f32 * 0.08;
            let z = if (row + col) % 2 == 0 { 0.0 } else { 0.12 };
            positions.push([x, y, z]);
        }
    }
    let mut indices = Vec::with_capacity(grid_side * grid_side * 6);
    for row in 0..grid_side {
        for col in 0..grid_side {
            let tl = (row * verts_per_row + col) as u32;
            let tr = tl + 1;
            let bl = ((row + 1) * verts_per_row + col) as u32;
            let br = bl + 1;
            indices.extend_from_slice(&[tl, tr, br, tl, br, bl]);
        }
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

fn build_hard_seam_cube_mesh() -> Mesh {
    let face_defs: [([f32; 3], [[f32; 3]; 4], [f32; 4]); 6] = [
        (
            [0.0, 0.0, 1.0],
            [
                [0.0, 0.0, 1.0],
                [1.0, 0.0, 1.0],
                [1.0, 1.0, 1.0],
                [0.0, 1.0, 1.0],
            ],
            [1.0, 0.0, 0.0, 1.0],
        ),
        (
            [0.0, 0.0, -1.0],
            [
                [1.0, 0.0, 0.0],
                [0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [1.0, 1.0, 0.0],
            ],
            [0.0, 1.0, 0.0, 1.0],
        ),
        (
            [1.0, 0.0, 0.0],
            [
                [1.0, 0.0, 1.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [1.0, 1.0, 1.0],
            ],
            [0.0, 0.0, 1.0, 1.0],
        ),
        (
            [-1.0, 0.0, 0.0],
            [
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 1.0],
                [0.0, 1.0, 1.0],
                [0.0, 1.0, 0.0],
            ],
            [1.0, 1.0, 0.0, 1.0],
        ),
        (
            [0.0, 1.0, 0.0],
            [
                [0.0, 1.0, 1.0],
                [1.0, 1.0, 1.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            [1.0, 0.0, 1.0, 1.0],
        ),
        (
            [0.0, -1.0, 0.0],
            [
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 0.0, 1.0],
                [0.0, 0.0, 1.0],
            ],
            [0.0, 1.0, 1.0, 1.0],
        ),
    ];

    let mut positions = Vec::with_capacity(24);
    let mut normals = Vec::with_capacity(24);
    let mut uvs = Vec::with_capacity(24);
    let mut colors = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    let face_uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];

    for (face_idx, (normal, corners, color)) in face_defs.into_iter().enumerate() {
        let base = (face_idx * 4) as u32;
        for (corner_idx, pos) in corners.into_iter().enumerate() {
            positions.push(pos);
            normals.push(normal);
            uvs.push(face_uvs[corner_idx]);
            colors.push(color);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uvs);
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

fn triangle_positions(mesh: &Mesh) -> Vec<[[f32; 3]; 3]> {
    let Some(VertexAttributeValues::Float32x3(positions)) =
        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
    else {
        return Vec::new();
    };
    let indices: Vec<usize> = match mesh.indices() {
        Some(Indices::U16(values)) => values.iter().map(|&idx| usize::from(idx)).collect(),
        Some(Indices::U32(values)) => values.iter().map(|&idx| idx as usize).collect(),
        None => (0..positions.len()).collect(),
    };
    indices
        .chunks_exact(3)
        .map(|tri| [positions[tri[0]], positions[tri[1]], positions[tri[2]]])
        .collect()
}

fn build_presentation_harness_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        TransformPlugin,
        VisibilityPlugin,
        CameraProjectionPlugin,
        GizmoPlugin,
        OverlaysPlugin,
    ))
    .init_asset::<Mesh>()
    .init_asset::<bevy::mesh::skinning::SkinnedMeshInverseBindposes>()
    .init_asset::<StandardMaterial>()
    .init_asset::<SectionClipMaterial>()
    .init_resource::<ViewportNavigationInput>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<CameraMount>()
    .init_resource::<StageInfo>()
    .init_resource::<SceneAnchorIndex>()
    .init_resource::<SelectedTargets>()
    .init_resource::<ViewportEventOutbox>()
    .init_resource::<ClearColor>()
    .init_resource::<FallbackMaterialColor>()
    .init_resource::<GizmoOptions>()
    .init_resource::<GroundGrid>()
    .init_resource::<WireframeConfig>()
    .init_resource::<ViewQualityGovernor>();
    app
}

fn measure_residency_accounting(sample_mesh: &Mesh) -> Result<(u64, u64)> {
    let mut authority = ResidencyAuthority::with_budgets(ResidencyBudgets::default());
    let scene_id = SceneId::new_v4();
    authority.register_scene_generation(scene_id, 1);

    let mut mesh_assets = Assets::<Mesh>::default();
    let payload_count = 8usize;
    let payload_bytes = mesh_cpu_bytes(sample_mesh).max(1024);

    for idx in 0..payload_count {
        let mut digest_bytes = [0u8; 32];
        digest_bytes[0] = (idx + 1) as u8;
        let key = ScenePayloadKey {
            scene_id,
            blob_hash: HashDigest::new(digest_bytes),
        };
        assert!(authority.request_reason(
            key,
            ResidencyReason::CameraNear,
            1,
            payload_bytes,
            payload_bytes,
        ));
        let job = authority
            .begin_next_load()
            .context("residency load job dequeued")?;
        assert!(authority.complete_cached_cpu(job, sample_mesh.clone()));
    }

    let uploaded = authority.pump_uploads(&mut mesh_assets, None);
    assert_eq!(uploaded.len(), payload_count);
    let (cpu_bytes, gpu_bytes) = authority.accounted_bytes();
    assert!(cpu_bytes > 0 && gpu_bytes > 0);

    // Verify adaptive upload-rate throttling keeps already-resident assets intact.
    authority.set_upload_bytes_per_frame(256 * 1024);
    let (after_cpu, after_gpu) = authority.accounted_bytes();
    assert_eq!((after_cpu, after_gpu), (cpu_bytes, gpu_bytes));
    let first_key = ScenePayloadKey {
        scene_id,
        blob_hash: HashDigest::new({
            let mut b = [0u8; 32];
            b[0] = 1;
            b
        }),
    };
    assert_eq!(
        authority.state(&first_key),
        Some(PayloadResidencyState::GpuResident)
    );
    Ok((cpu_bytes, gpu_bytes))
}

fn run_governor_before_after_comparison() -> Vec<GovernorScenarioComparisonRow> {
    let scenarios: [(&'static str, &'static str, GovernorFrameSample); 4] = [
        (
            "cpu_submit_pressure",
            "cpu_submit",
            GovernorFrameSample {
                epoch: 1,
                target_frame_ms: 16.666,
                cpu_duration_ms: 34.0,
                gpu_duration_ms: Some(9.0),
                gpu_timing_available: true,
                upload_duration_ms: Some(1.0),
                submitted_draw_batches: Some(450),
                submitted_triangles: Some(120_000),
                draw_counters_complete: true,
                includes_gpu_indirect_culling: false,
                condition: FrameSampleCondition::SteadyState,
            },
        ),
        (
            "gpu_geometry_pressure",
            "gpu_geometry",
            GovernorFrameSample {
                epoch: 1,
                target_frame_ms: 16.666,
                cpu_duration_ms: 7.5,
                gpu_duration_ms: Some(32.0),
                gpu_timing_available: true,
                upload_duration_ms: None,
                submitted_draw_batches: Some(2_800),
                submitted_triangles: Some(950_000),
                draw_counters_complete: true,
                includes_gpu_indirect_culling: false,
                condition: FrameSampleCondition::SteadyState,
            },
        ),
        (
            "gpu_pixel_pressure",
            "gpu_pixel",
            GovernorFrameSample {
                epoch: 1,
                target_frame_ms: 16.666,
                cpu_duration_ms: 6.5,
                gpu_duration_ms: Some(30.0),
                gpu_timing_available: true,
                upload_duration_ms: None,
                submitted_draw_batches: Some(180),
                submitted_triangles: Some(80_000),
                draw_counters_complete: true,
                includes_gpu_indirect_culling: false,
                condition: FrameSampleCondition::SteadyState,
            },
        ),
        (
            "upload_bandwidth_pressure",
            "upload",
            GovernorFrameSample {
                epoch: 1,
                target_frame_ms: 16.666,
                cpu_duration_ms: 26.0,
                gpu_duration_ms: Some(6.0),
                gpu_timing_available: true,
                upload_duration_ms: Some(18.0),
                submitted_draw_batches: Some(220),
                submitted_triangles: Some(110_000),
                draw_counters_complete: true,
                includes_gpu_indirect_culling: false,
                condition: FrameSampleCondition::SteadyState,
            },
        ),
    ];

    let mut rows = Vec::with_capacity(scenarios.len());
    for (scenario, expected_label, sample) in scenarios {
        let mut fixed_gov = ViewQualityGovernor::default();
        fixed_gov.sync_configuration(QualityPolicy::Fixed, QualityFloor::Low);
        fixed_gov.reset_for_epoch(1);

        let mut adaptive_gov = ViewQualityGovernor::default();
        adaptive_gov.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
        adaptive_gov.reset_for_epoch(1);

        let mut now = Instant::now();
        for _ in 0..24 {
            assert_eq!(
                fixed_gov.observe(sample, now),
                GovernorStepOutcome::FixedUnchanged
            );
            let _ = adaptive_gov.observe(sample, now);
            now += Duration::from_millis(60);
        }

        let fixed_dir = fixed_gov.directives();
        let adaptive_dir = adaptive_gov.directives();
        assert_eq!(fixed_dir, AdaptiveQualityDirectives::baseline());
        assert!(matches!(
            adaptive_dir.resolution_sampling,
            ResolutionSamplingAdaptation::RetainedFixed { .. }
        ));

        match expected_label {
            "cpu_submit" => {
                assert_eq!(adaptive_gov.bottleneck(), BottleneckKind::CpuSubmit);
                assert!(adaptive_dir.edge_budget_scale < 1.0);
                assert!(adaptive_dir.lod_threshold_scale > 1.0);
                assert!(adaptive_dir.shadow_cascade_cap < 4);
                assert!(adaptive_dir.upload_budget_scale < 1.0);
            }
            "gpu_geometry" => {
                assert_eq!(adaptive_gov.bottleneck(), BottleneckKind::GpuGeometry);
                assert!(adaptive_dir.edge_budget_scale < 1.0);
                assert!(adaptive_dir.lod_threshold_scale > 1.0);
                assert!(adaptive_dir.shadow_cascade_cap < 4);
                assert!((adaptive_dir.upload_budget_scale - 1.0).abs() < f32::EPSILON);
            }
            "gpu_pixel" => {
                assert_eq!(adaptive_gov.bottleneck(), BottleneckKind::GpuPixel);
                assert!((adaptive_dir.edge_budget_scale - 1.0).abs() < f32::EPSILON);
                assert!((adaptive_dir.lod_threshold_scale - 1.0).abs() < f32::EPSILON);
                assert!(adaptive_dir.shadow_cascade_cap < 4);
                assert!(adaptive_dir.shadow_map_size_scale < 1.0);
                assert!((adaptive_dir.upload_budget_scale - 1.0).abs() < f32::EPSILON);
            }
            "upload" => {
                assert_eq!(adaptive_gov.bottleneck(), BottleneckKind::Upload);
                assert!((adaptive_dir.edge_budget_scale - 1.0).abs() < f32::EPSILON);
                assert!((adaptive_dir.lod_threshold_scale - 1.0).abs() < f32::EPSILON);
                assert_eq!(adaptive_dir.shadow_cascade_cap, 4);
                assert!(adaptive_dir.upload_budget_scale < 1.0);
            }
            other => panic!("unexpected governor scenario label {other}"),
        }

        rows.push(GovernorScenarioComparisonRow {
            scenario,
            bottleneck: expected_label,
            fixed_edge_budget_scale: fixed_dir.edge_budget_scale,
            adaptive_edge_budget_scale: adaptive_dir.edge_budget_scale,
            fixed_lod_threshold_scale: fixed_dir.lod_threshold_scale,
            adaptive_lod_threshold_scale: adaptive_dir.lod_threshold_scale,
            fixed_shadow_cascade_cap: fixed_dir.shadow_cascade_cap,
            adaptive_shadow_cascade_cap: adaptive_dir.shadow_cascade_cap,
            fixed_shadow_map_size_scale: fixed_dir.shadow_map_size_scale,
            adaptive_shadow_map_size_scale: adaptive_dir.shadow_map_size_scale,
            fixed_upload_budget_scale: fixed_dir.upload_budget_scale,
            adaptive_upload_budget_scale: adaptive_dir.upload_budget_scale,
            resolution_sampling_retained_fixed: matches!(
                adaptive_dir.resolution_sampling,
                ResolutionSamplingAdaptation::RetainedFixed { .. }
            ),
        });
    }
    rows
}

fn run_presentation_mode_comparisons() -> Result<Vec<PresentationModeRow>> {
    let mut app = build_presentation_harness_app();
    let shared_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(build_corrugated_panel_mesh(70));
    let base_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());

    // Spawn 60 front-of-camera visible entities + 10 explicitly hidden entities
    // sharing one high-crease mesh (~5,100 feature-edge / ~7,600 wireframe segments each).
    for idx in 0..60usize {
        let x = (idx % 10) as f32 * 5.0 - 22.5;
        let y = (idx / 10) as f32 * 5.0;
        let tf = Transform::from_xyz(x, y, -12.0);
        app.world_mut().spawn((
            UsdPrimRef::new(format!("/World/VisiblePanel_{idx:02}")),
            Mesh3d(shared_mesh.clone()),
            MeshMaterial3d(base_mat.clone()),
            tf,
            GlobalTransform::from(tf),
            Visibility::Visible,
            ViewVisibility::VISIBLE,
        ));
    }
    for idx in 0..10usize {
        let tf = Transform::from_xyz(idx as f32 * 4.0, 0.0, 40.0);
        app.world_mut().spawn((
            UsdPrimRef::new(format!("/World/HiddenPanel_{idx:02}")),
            Mesh3d(shared_mesh.clone()),
            MeshMaterial3d(base_mat.clone()),
            tf,
            GlobalTransform::from(tf),
            Visibility::Hidden,
            ViewVisibility::HIDDEN,
        ));
    }

    let cam_tf =
        Transform::from_xyz(0.0, 12.0, 62.0).looking_at(Vec3::new(0.0, 12.0, -12.0), Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        Camera::default(),
        cam_tf,
        GlobalTransform::from(cam_tf),
        Projection::Perspective(PerspectiveProjection {
            far: 500.0,
            ..Default::default()
        }),
    ));

    let modes: [(&'static str, RendererConfiguration); 4] = [
        (
            "shaded",
            RendererConfiguration {
                edges: false,
                feature_edges: false,
                quality_policy: QualityPolicy::Fixed,
                ..Default::default()
            },
        ),
        (
            "feature_edges_adaptive",
            RendererConfiguration {
                edges: false,
                feature_edges: true,
                feature_edge_crease_angle_deg: 30,
                quality_policy: QualityPolicy::Adaptive,
                quality_floor: QualityFloor::Medium,
                ..Default::default()
            },
        ),
        (
            "wireframe_fixed_bypass",
            RendererConfiguration {
                edges: true,
                feature_edges: false,
                quality_policy: QualityPolicy::Fixed,
                ..Default::default()
            },
        ),
        (
            "wireframe_adaptive_budgeted",
            RendererConfiguration {
                edges: true,
                feature_edges: false,
                quality_policy: QualityPolicy::Adaptive,
                quality_floor: QualityFloor::Medium,
                ..Default::default()
            },
        ),
    ];

    let mut rows = Vec::with_capacity(modes.len());
    for (label, config) in modes {
        app.world_mut().resource_mut::<DisplayToggles>().renderer = config.clone();
        app.world_mut()
            .resource_mut::<ViewQualityGovernor>()
            .sync_configuration(config.quality_policy, config.quality_floor);

        let mut samples = Vec::with_capacity(PRESENTATION_MEASURED_FRAMES);
        for frame in 0..(WARMUP_SAMPLES + PRESENTATION_MEASURED_FRAMES) {
            let started = Instant::now();
            app.update();
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            if frame >= WARMUP_SAMPLES {
                samples.push(elapsed_ms);
            }
        }
        let stats = *app.world().resource::<EdgeOverlayStats>();
        match label {
            "shaded" => {
                assert!(!stats.enabled);
                assert_eq!(stats.total_segments, 0);
            }
            "feature_edges_adaptive" => {
                assert!(stats.enabled && stats.feature_edges_active);
                assert_eq!(
                    stats.cached_meshes, 1,
                    "shared mesh must produce one cached feature-edge mesh"
                );
                assert!(
                    stats.total_segments > 0 && stats.total_segments <= 250_000,
                    "adaptive feature edges must enforce progressive segment cap (got {})",
                    stats.total_segments
                );
            }
            "wireframe_fixed_bypass" => {
                assert!(stats.enabled && !stats.feature_edges_active);
                assert!(
                    stats.total_segments > 250_000,
                    "fixed-quality wireframe must bypass progressive segment budget (got {})",
                    stats.total_segments
                );
                assert!(!stats.grouped_outline_fallback);
            }
            "wireframe_adaptive_budgeted" => {
                assert!(stats.enabled && !stats.feature_edges_active);
                assert!(
                    stats.total_segments > 0 && stats.total_segments <= 250_000,
                    "adaptive wireframe must enforce progressive segment budget (got {})",
                    stats.total_segments
                );
            }
            other => panic!("unexpected presentation mode label {other}"),
        }

        rows.push(PresentationModeRow {
            mode_label: label,
            cpu_frame_latency: summarize_nearest_rank(&samples)
                .context("presentation mode percentile summary")?,
            edge_enabled: stats.enabled,
            feature_edges_active: stats.feature_edges_active,
            cached_edge_meshes: stats.cached_meshes,
            edge_mesh_builds: stats.mesh_builds,
            total_segments: stats.total_segments,
            grouped_outline_fallback: stats.grouped_outline_fallback,
        });
    }
    Ok(rows)
}

fn arcball_camera(app: &App, entity: Entity) -> Result<&ArcballCamera> {
    app.world()
        .get::<ArcballCamera>(entity)
        .context("viewport camera entity has ArcballCamera")
}

fn export_runtime_report_if_requested(report: &RuntimeQualificationBaselineReport) -> Result<()> {
    let Ok(output_path) = std::env::var("USDHUB_RUNTIME_BASELINE_OUT") else {
        return Ok(());
    };
    let trimmed = output_path.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let path = PathBuf::from(trimmed);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("write runtime baseline report to {}", path.display()))?;
    Ok(())
}

#[test]
fn runtime_qualification_baseline_measures_activation_navigation_selection_governor_and_modes()
-> Result<()> {
    let scene_dir = TempDir::new()?;
    let root_path = write_composed_bim_scene(scene_dir.path())?;
    let root_name = root_path
        .file_name()
        .context("root scene filename")?
        .to_string_lossy()
        .into_owned();
    let digests_before = snapshot_directory_digests(scene_dir.path())?;

    // 1. Cold vs warm activation via production `configure_generic_viewport_core`
    //    and `StandaloneCacheStore` (`ProjectionSeed` hydration).
    let mut cold_samples = Vec::with_capacity(ACTIVATION_MEASURED_SAMPLES);
    let mut warm_samples = Vec::with_capacity(ACTIVATION_MEASURED_SAMPLES);

    let shared_cache_dir = TempDir::new()?;
    let shared_store = StandaloneCacheStore::new(shared_cache_dir.path());

    let activation_warmup = if cfg!(debug_assertions)
        && std::env::var_os("USDHUB_RUNTIME_BASELINE_OUT").is_none()
    {
        1
    } else {
        WARMUP_SAMPLES
    };
    let activation_measured = if cfg!(debug_assertions)
        && std::env::var_os("USDHUB_RUNTIME_BASELINE_OUT").is_none()
    {
        3
    } else {
        ACTIVATION_MEASURED_SAMPLES
    };

    for run in 0..(activation_warmup + activation_measured) {
        let cold_cache_dir = TempDir::new()?;
        let cold_store = StandaloneCacheStore::new(cold_cache_dir.path());
        let mut cold_app = minimal_standalone_viewport_app(&root_name, scene_dir.path(), &cold_store);
        let started = Instant::now();
        let handle = run_until_standalone_cache_ready(&mut cold_app)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(
            !handle.0.hydrated_from_cache,
            "cold standalone open must be a cache miss"
        );
        if run >= activation_warmup {
            cold_samples.push(elapsed_ms);
        }
    }

    // Seed the persistent store once, then run warmup + measured warm activations.
    let published = {
        let mut seed_app =
            minimal_standalone_viewport_app(&root_name, scene_dir.path(), &shared_store);
        let handle = run_until_standalone_cache_ready(&mut seed_app)?;
        assert!(!handle.0.hydrated_from_cache);
        handle.0
    };
    let nmsh_logical_transfer_bytes: u64 =
        published.meshes.iter().map(|entry| entry.byte_len).sum();
    let (unique_nmsh_blobs_on_disk, nmsh_deduplicated_disk_bytes) =
        count_directory_bytes(&published.blob_root)?;
    assert!(nmsh_logical_transfer_bytes > 0);
    assert!(nmsh_deduplicated_disk_bytes > 0);
    assert!(unique_nmsh_blobs_on_disk > 0);

    let mut warm_hydrated_from_cache = false;
    let mut warm_pending_seed = usize::MAX;
    for run in 0..(activation_warmup + activation_measured) {
        let mut warm_app =
            minimal_standalone_viewport_app(&root_name, scene_dir.path(), &shared_store);
        let started = Instant::now();
        let handle = run_until_standalone_cache_ready(&mut warm_app)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(
            handle.0.hydrated_from_cache,
            "warm standalone open must hydrate from StandaloneCacheStore"
        );
        assert_eq!(handle.0.meshes, published.meshes);
        if run >= activation_warmup {
            warm_samples.push(elapsed_ms);
        }
        warm_hydrated_from_cache = handle.0.hydrated_from_cache;
        warm_pending_seed = warm_app.world().resource::<ProjectionSeed>().pending_meshes();
    }
    assert!(warm_hydrated_from_cache);
    assert_eq!(warm_pending_seed, 0);

    let cold_latency =
        summarize_nearest_rank(&cold_samples).context("cold activation percentiles")?;
    let warm_latency =
        summarize_nearest_rank(&warm_samples).context("warm activation percentiles")?;

    // 2. Full interactive viewport app for telemetry, camera navigation, and
    //    selection/hierarchy benchmarks.
    let mut app = minimal_standalone_viewport_app(&root_name, scene_dir.path(), &shared_store);
    app.add_plugins((
        TransformPlugin,
        VisibilityPlugin,
        CameraProjectionPlugin,
        GizmoPlugin,
        OverlaysPlugin,
    ))
        .init_resource::<CurrentHierarchyProjection>()
        .init_resource::<GizmoOptions>()
        .init_resource::<WireframeConfig>()
        .init_resource::<RendererCounters>()
        .init_resource::<ViewQualityGovernor>()
        .init_resource::<PendingNavigationInput>()
        .add_systems(First, start_frame_timing_system)
        .add_systems(Last, collect_renderer_counters_system)
        .add_systems(
            Update,
            (
                inject_navigation_input
                    .after(ArcballCameraSet::PrepareInput)
                    .before(ArcballCameraSet::ApplyInput),
                refresh_scene_anchor_index,
            ),
        );
    register_scene_index_observers(&mut app);
    install_gpu_timestamps(&mut app);
    install_render_telemetry(&mut app);

    let active_handle = run_until_standalone_cache_ready(&mut app)?;
    assert!(active_handle.0.hydrated_from_cache);

    // Wait for SceneAnchorIndex progressive publication to settle.
    for _ in 0..16 {
        app.update();
        if app.world().resource::<SceneAnchorIndex>().has_published_nodes() {
            break;
        }
    }
    assert!(
        app.world()
            .resource::<SceneAnchorIndex>()
            .has_published_nodes(),
        "SceneAnchorIndex must publish hierarchy nodes for composed BIM stage"
    );

    // Collect authoritative memory, cache, and ResidencyAuthority telemetry.
    let sample_mesh = app
        .world()
        .resource::<Assets<Mesh>>()
        .iter()
        .next()
        .map(|(_, mesh)| mesh.clone())
        .context("projected BIM mesh exists")?;
    let (residency_accounted_cpu_bytes, residency_accounted_gpu_bytes) =
        measure_residency_accounting(&sample_mesh)?;

    let memory_and_cache = {
        let prim_count = app.world().resource::<PrimEntities>().len();
        let mut mesh_query = app.world_mut().query::<&Mesh3d>();
        let mesh_entity_count = mesh_query.iter(app.world()).count();
        let meshes = app.world().resource::<Assets<Mesh>>();
        let unique_mesh_assets = meshes.len();
        let estimated_mesh_cpu_bytes = total_mesh_assets_cpu_bytes(meshes);
        let proj = app.world().resource::<ProjectionCache>().stats();
        let mat = app.world().resource::<UsdMaterialCache>().stats();
        let tex = app.world().resource::<UsdTextureCache>().stats();
        let materials = app.world().resource::<Assets<StandardMaterial>>();
        let opaque_materials = materials
            .iter()
            .filter(|(_, m)| matches!(m.alpha_mode, AlphaMode::Opaque))
            .count();
        let transparent_materials = materials
            .iter()
            .filter(|(_, m)| !matches!(m.alpha_mode, AlphaMode::Opaque))
            .count();
        MemoryAndCacheTelemetry {
            prim_count,
            mesh_entity_count,
            unique_mesh_assets,
            estimated_mesh_cpu_bytes,
            projection_cache: CacheCounterSummary {
                lookups: proj.lookups,
                hits: proj.hits,
                misses: proj.misses,
            },
            material_cache: CacheCounterSummary {
                lookups: mat.lookups,
                hits: mat.hits,
                misses: mat.misses,
            },
            opaque_materials,
            transparent_materials,
            texture_cache: CacheCounterSummary {
                lookups: tex.lookups,
                hits: tex.hits,
                misses: tex.misses,
            },
            texture_decode_calls: tex.decode_calls,
            texture_load_failures: tex.load_failures,
            residency_accounted_cpu_bytes,
            residency_accounted_gpu_bytes,
            nmsh_logical_transfer_bytes,
            nmsh_deduplicated_disk_bytes,
        }
    };
    assert_eq!(memory_and_cache.mesh_entity_count, 280);
    assert!(memory_and_cache.opaque_materials >= 3);
    assert!(memory_and_cache.transparent_materials >= 1);
    assert_eq!(memory_and_cache.texture_load_failures, 0);

    // 3. Representative camera navigation (orbit, pan, zoom, fly-to across >= 20 frames).
    let cam_entity = app
        .world_mut()
        .query_filtered::<Entity, With<Camera3d>>()
        .single(app.world())
        .expect("generic viewport spawns a Camera3d");
    {
        let projection = Projection::Perspective(PerspectiveProjection {
            aspect_ratio: 1280.0 / 720.0,
            ..Default::default()
        });
        let clip = projection.get_clip_from_view();
        if let Some(mut camera) = app.world_mut().get_mut::<Camera>(cam_entity) {
            camera.computed.target_info = Some(RenderTargetInfo {
                physical_size: UVec2::new(1280, 720),
                scale_factor: 1.0,
            });
            camera.computed.clip_from_view = clip;
        }
        if let Some(mut arcball) = app.world_mut().get_mut::<ArcballCamera>(cam_entity) {
            arcball.focus = Vec3::new(0.0, 5.0, 0.0);
            arcball.distance = 32.0;
        }
        let arcball_snapshot = arcball_camera(&app, cam_entity)?.clone();
        if let Some(mut tf) = app.world_mut().get_mut::<Transform>(cam_entity) {
            apply_rig(&arcball_snapshot, &mut tf);
        }
    }

    for _ in 0..WARMUP_SAMPLES {
        app.update();
    }

    let viewport = Vec2::new(1280.0, 720.0);
    let mut nav_samples = Vec::with_capacity(NAVIGATION_MEASURED_FRAMES);

    let yaw_before_orbit = arcball_camera(&app, cam_entity)?.yaw;
    for _ in 0..7 {
        {
            let mut pending = app.world_mut().resource_mut::<PendingNavigationInput>();
            pending.active = true;
            pending.focused = true;
            pending.viewport_size = viewport;
            pending.buttons = PointerButtons {
                primary: true,
                secondary: true,
                auxiliary: false,
            };
            pending.pointer_delta = Vec2::new(18.0, -6.0);
            pending.wheel_delta = Vec2::ZERO;
        }
        let started = Instant::now();
        app.update();
        nav_samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let orbit_yaw_delta_rad = (arcball_camera(&app, cam_entity)?.yaw - yaw_before_orbit).abs();

    let focus_before_pan = arcball_camera(&app, cam_entity)?.focus;
    for _ in 0..7 {
        {
            let mut pending = app.world_mut().resource_mut::<PendingNavigationInput>();
            pending.active = true;
            pending.focused = true;
            pending.viewport_size = viewport;
            pending.buttons = PointerButtons {
                primary: false,
                secondary: false,
                auxiliary: true,
            };
            pending.pointer_delta = Vec2::new(14.0, 8.0);
            pending.wheel_delta = Vec2::ZERO;
        }
        let started = Instant::now();
        app.update();
        nav_samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let pan_focus_delta_m = arcball_camera(&app, cam_entity)?
        .focus
        .distance(focus_before_pan);

    let dist_before_zoom = arcball_camera(&app, cam_entity)?.distance;
    for _ in 0..7 {
        {
            let mut pending = app.world_mut().resource_mut::<PendingNavigationInput>();
            pending.active = true;
            pending.focused = true;
            pending.viewport_size = viewport;
            pending.buttons = PointerButtons::default();
            pending.pointer_delta = Vec2::ZERO;
            pending.wheel_delta = Vec2::new(0.0, 2.5);
        }
        let started = Instant::now();
        app.update();
        nav_samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let zoom_distance_delta_m = (arcball_camera(&app, cam_entity)?.distance - dist_before_zoom).abs();

    app.world_mut().resource_mut::<PendingNavigationInput>().active = false;
    let focus_before_fly = arcball_camera(&app, cam_entity)?.focus;
    let dist_before_fly = arcball_camera(&app, cam_entity)?.distance;
    {
        let mut fly = app.world_mut().resource_mut::<FlyTo>();
        fly.start_focus = focus_before_fly;
        fly.start_distance = dist_before_fly;
        fly.target_focus = Vec3::new(10.0, 12.0, -8.0);
        fly.target_distance = 14.0;
        fly.duration = 0.05;
        fly.remaining = 0.05;
    }
    for _ in 0..7 {
        let started = Instant::now();
        app.update();
        nav_samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let fly_to_focus_delta_m = arcball_camera(&app, cam_entity)?
        .focus
        .distance(focus_before_fly);

    assert!(orbit_yaw_delta_rad > 1e-4, "orbit input must rotate camera");
    assert!(pan_focus_delta_m > 1e-4, "pan input must translate focus");
    assert!(
        zoom_distance_delta_m > 1e-4,
        "wheel zoom must adjust camera distance"
    );
    assert!(
        fly_to_focus_delta_m > 1e-3,
        "FlyTo transition must interpolate camera focus"
    );

    let gpu_timing = app.world().resource::<GpuTimestampCollector>().snapshot();
    assert_eq!(
        gpu_timing.availability,
        GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
        }
    );
    assert_eq!(
        gpu_timing.collection_state,
        GpuTimingCollectionState::Disabled
    );
    assert_eq!(gpu_timing.sample_count, 0);
    assert_eq!(gpu_timing.latest_gpu_duration_ms, None);
    assert_eq!(gpu_timing.median_gpu_ms, None);
    assert_eq!(gpu_timing.p95_gpu_ms, None);
    assert_eq!(gpu_timing.p99_gpu_ms, None);

    // 4. Selection and hierarchy operations across >= 20 measured iterations.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .feature_edges = true;
    app.update();

    let candidate_paths: Vec<String> = {
        let prim_entities = app.world().resource::<PrimEntities>();
        let path_store = app.world().resource::<PathStore>();
        let mut paths: Vec<String> = prim_entities
            .iter(path_store)
            .filter_map(|(path, _)| {
                (path.contains("/Column_") || path.contains("/Glazing_") || path.contains("/Door_"))
                    .then(|| path.to_owned())
            })
            .collect();
        paths.sort();
        paths
    };
    assert!(
        candidate_paths.len() >= SELECTION_MEASURED_ITERATIONS,
        "composed BIM scene must provide >= {} selectable prims",
        SELECTION_MEASURED_ITERATIONS
    );

    let mut selection_samples = Vec::with_capacity(SELECTION_MEASURED_ITERATIONS);
    let mut resolved_targets = 0usize;
    let mut published_hierarchy_prims = 0u32;

    for idx in 0..(WARMUP_SAMPLES + SELECTION_MEASURED_ITERATIONS) {
        let target_path = &candidate_paths[idx % candidate_paths.len()];
        let anchor = SceneAnchor::active_session(target_path.clone());
        let started = Instant::now();
        {
            let mut selected = app.world_mut().resource_mut::<SelectedTargets>();
            selected.clear().expect("clear selection");
            selected
                .add(anchor.clone(), true)
                .expect("add selection target");
        }
        {
            let index = app.world().resource::<SceneAnchorIndex>();
            let roots = index.roots_read_model();
            published_hierarchy_prims = roots.total_prims;
            if let Some(root_node) = roots.prims.first() {
                let _children = index.children_page(Some(&root_node.anchor), 0, 64);
            }
            let _search = index.search_match_for_path(target_path);
            let entities = index.resolve_all_by_prim_path(target_path);
            if index.resolve(&anchor).is_some() || !entities.is_empty() {
                resolved_targets += 1;
            }
        }
        app.update();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if idx >= WARMUP_SAMPLES {
            selection_samples.push(elapsed_ms);
        }
    }

    assert!(published_hierarchy_prims >= 240);
    assert!(
        resolved_targets >= SELECTION_MEASURED_ITERATIONS,
        "SceneAnchorIndex must resolve selected BIM targets"
    );
    let edge_stats_after_selection = *app.world().resource::<EdgeOverlayStats>();
    assert!(edge_stats_after_selection.feature_edges_active);
    assert!(
        edge_stats_after_selection.total_segments > 0,
        "expected feature edge segments > 0 after selection pass (stats={edge_stats_after_selection:?})"
    );
    assert!(
        app.world()
            .resource::<SelectedRenderableProjection>()
            .generation()
            > 0
    );

    // 5. Comparable before-and-after governor & presentation mode comparisons.
    let governor_fixed_vs_adaptive = run_governor_before_after_comparison();
    let presentation_modes = run_presentation_mode_comparisons()?;

    // 6. Canonical USD files must be byte-for-byte unchanged across all workloads.
    let digests_after = snapshot_directory_digests(scene_dir.path())?;
    assert_eq!(
        digests_before, digests_after,
        "canonical BIM USD files must never be mutated during runtime qualification"
    );

    let report = RuntimeQualificationBaselineReport {
        schema: "usdhub.render_runtime_qualification_baseline.v1",
        build_profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        canonical_files_verified: digests_after.len(),
        cold_vs_warm_activation: ColdVsWarmActivationSummary {
            p50_speedup_ratio: cold_latency.p50_ms / warm_latency.p50_ms.max(1.0e-6),
            cold_latency,
            warm_latency,
            cached_mesh_entries: published.meshes.len(),
            unique_nmsh_blobs_on_disk,
            nmsh_logical_transfer_bytes,
            nmsh_deduplicated_disk_bytes,
            warm_hydrated_from_cache,
            warm_pending_seed_meshes_after_activation: warm_pending_seed,
        },
        memory_and_cache,
        camera_navigation: CameraNavigationSummary {
            cpu_frame_latency: summarize_nearest_rank(&nav_samples)
                .context("navigation frame percentiles")?,
            orbit_frames: 7,
            pan_frames: 7,
            zoom_frames: 7,
            fly_to_frames: 7,
            orbit_yaw_delta_rad,
            pan_focus_delta_m,
            zoom_distance_delta_m,
            fly_to_focus_delta_m,
            gpu_timing,
        },
        selection_and_hierarchy: SelectionHierarchySummary {
            operation_latency: summarize_nearest_rank(&selection_samples)
                .context("selection hierarchy percentiles")?,
            published_hierarchy_prims,
            resolved_targets,
            feature_edges_active: edge_stats_after_selection.feature_edges_active,
            pinned_overlay_segments: edge_stats_after_selection.total_segments,
        },
        governor_fixed_vs_adaptive,
        presentation_modes,
    };

    let serialized = serde_json::to_string(&report)?;
    ensure!(serialized.contains("cold_vs_warm_activation"));
    ensure!(serialized.contains("presentation_modes"));
    export_runtime_report_if_requested(&report)?;

    println!(
        "[runtime-qualification-baseline] profile={} cold_p50={:.3}ms warm_p50={:.3}ms speedup={:.2}x nmsh_disk_bytes={} nav_p50={:.3}ms sel_p50={:.3}ms residency_cpu={} residency_gpu={}",
        report.build_profile,
        report.cold_vs_warm_activation.cold_latency.p50_ms,
        report.cold_vs_warm_activation.warm_latency.p50_ms,
        report.cold_vs_warm_activation.p50_speedup_ratio,
        report.cold_vs_warm_activation.nmsh_deduplicated_disk_bytes,
        report.camera_navigation.cpu_frame_latency.p50_ms,
        report.selection_and_hierarchy.operation_latency.p50_ms,
        report.memory_and_cache.residency_accounted_cpu_bytes,
        report.memory_and_cache.residency_accounted_gpu_bytes,
    );
    Ok(())
}

#[test]
fn render_derivative_preserves_transparent_order_and_reverses_opaque_bijection() {
    let canonical = build_hard_seam_cube_mesh();
    let canonical_triangles = triangle_positions(&canonical);
    let canonical_blob_id = BlobId("sha256:canonical-bim-glazing-and-steel".to_owned());
    let byte_size = mesh_cpu_bytes(&canonical);
    let policy = RenderDerivativePolicy::Enabled {
        overdraw: OverdrawMode::OpaqueQualified,
    };

    // Transparent glazing must preserve exact canonical triangle draw order and budget.
    let mut transparent_budget = MAX_IN_MEMORY_DERIVATIVE_BYTES;
    let transparent_outcome = apply_render_derivative_policy(
        canonical.clone(),
        canonical_blob_id.0.as_str(),
        byte_size,
        policy,
        SurfaceTriangleOrderEligibility::PreserveOrder,
        &mut transparent_budget,
    );
    assert_eq!(transparent_budget, MAX_IN_MEMORY_DERIVATIVE_BYTES);
    match transparent_outcome {
        AppliedRenderDerivative::Preserved(mesh) => {
            assert_eq!(triangle_positions(&mesh), canonical_triangles);
        }
        AppliedRenderDerivative::Reordered { .. } => {
            panic!("transparent surfaces must never have triangle draw order reordered");
        }
    }

    // Opaque geometry is eligible for cache/overdraw derivative reordering with exact bijection.
    let mut opaque_budget = MAX_IN_MEMORY_DERIVATIVE_BYTES;
    let opaque_outcome = apply_render_derivative_policy(
        canonical.clone(),
        canonical_blob_id.0.as_str(),
        byte_size,
        policy,
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        &mut opaque_budget,
    );
    assert!(opaque_budget < MAX_IN_MEMORY_DERIVATIVE_BYTES);
    let AppliedRenderDerivative::Reordered {
        mesh: derived_mesh,
        source_triangles,
    } = opaque_outcome
    else {
        panic!("opaque hard-seam cube must produce a render derivative");
    };
    assert_eq!(source_triangles.len(), canonical_triangles.len());
    let unique_sources: HashSet<u32> = source_triangles.iter().copied().collect();
    assert_eq!(
        unique_sources.len(),
        canonical_triangles.len(),
        "source_triangles must be a bijection into canonical triangles"
    );

    let mut meshes = Assets::<Mesh>::default();
    let mesh_handle = meshes.add(derived_mesh);
    let mesh_id = mesh_handle.id();

    let mut derivative_index = RenderDerivativeIndex::default();
    derivative_index.replace_pending_stage_entries([(
        mesh_id,
        canonical_blob_id.clone(),
        source_triangles.clone(),
    )]);
    derivative_index.reset_for_stage_boundary();

    assert_eq!(
        derivative_index.canonical_blob_id(mesh_id),
        Some(&canonical_blob_id)
    );
    assert!(derivative_index.has_reordered_triangles(mesh_id));
    for (derived_tri, &expected_src) in source_triangles.iter().enumerate() {
        assert_eq!(
            derivative_index.canonical_triangle_index(mesh_id, derived_tri),
            Some(expected_src)
        );
    }

    // Restoring canonical order in-place must recover exact original triangle order
    // while retaining the canonical BlobId.
    let _restored = derivative_index.restore_canonical_triangle_order(mesh_id, &mut meshes);
    assert!(!derivative_index.has_reordered_triangles(mesh_id));
    assert_eq!(
        derivative_index.canonical_blob_id(mesh_id),
        Some(&canonical_blob_id)
    );
    let restored_mesh = meshes.get(mesh_id).expect("restored mesh still resident");
    assert_eq!(triangle_positions(restored_mesh), canonical_triangles);
}

#[test]
fn shared_edge_cache_refcounting_grouped_outline_fallback_and_wireframe_bypass() {
    let mut app = build_presentation_harness_app();
    app.world_mut().resource_mut::<DisplayToggles>().renderer = RendererConfiguration {
        edges: false,
        feature_edges: true,
        feature_edge_crease_angle_deg: 30,
        quality_policy: QualityPolicy::Fixed,
        ..Default::default()
    };

    let shared_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(build_corrugated_panel_mesh(70));
    let base_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());

    let mut entities = Vec::with_capacity(60);
    for idx in 0..60usize {
        let x = (idx % 10) as f32 * 5.0 - 22.5;
        let y = (idx / 10) as f32 * 5.0;
        let tf = Transform::from_xyz(x, y, -10.0);
        let entity = app
            .world_mut()
            .spawn((
                UsdPrimRef::new(format!("/World/Group_{idx:02}")),
                Mesh3d(shared_mesh.clone()),
                MeshMaterial3d(base_mat.clone()),
                SelectionBaseMaterial(base_mat.clone()),
                tf,
                GlobalTransform::from(tf),
                Visibility::Visible,
            ))
            .id();
        entities.push(entity);
    }

    let cam_tf =
        Transform::from_xyz(0.0, 14.0, 75.0).looking_at(Vec3::new(0.0, 14.0, -10.0), Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        Camera::default(),
        cam_tf,
        GlobalTransform::from(cam_tf),
        Projection::Perspective(PerspectiveProjection {
            far: 500.0,
            ..Default::default()
        }),
    ));

    // 60 selected entities * ~5,100 feature segments > 250,000 cap triggers grouped outline fallback
    // while building the shared edge mesh only once.
    app.update();
    let pinned_stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(pinned_stats.enabled && pinned_stats.feature_edges_active);
    assert_eq!(pinned_stats.mesh_builds, 1);
    assert_eq!(pinned_stats.cached_meshes, 1);
    assert!(
        pinned_stats.grouped_outline_fallback,
        "pinned overflow must activate grouped-outline fallback"
    );
    assert!(pinned_stats.total_segments <= 250_000);

    // Clearing selection exits grouped-outline fallback cleanly.
    for &entity in &entities {
        app.world_mut()
            .entity_mut(entity)
            .remove::<SelectionBaseMaterial>();
    }
    app.update();
    let cleared_stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(!cleared_stats.grouped_outline_fallback);

    // Fixed-quality wireframe bypasses the progressive segment budget cleanly.
    app.world_mut().resource_mut::<DisplayToggles>().renderer = RendererConfiguration {
        edges: true,
        feature_edges: false,
        quality_policy: QualityPolicy::Fixed,
        ..Default::default()
    };
    app.update();
    let wireframe_stats = *app.world().resource::<EdgeOverlayStats>();
    assert!(wireframe_stats.enabled && !wireframe_stats.feature_edges_active);
    assert!(wireframe_stats.total_segments > 250_000);
    assert!(!wireframe_stats.grouped_outline_fallback);

    // Despawning 59 of 60 consumers keeps the shared cached edge mesh alive via refcounting.
    for &entity in &entities[..59] {
        app.world_mut().despawn(entity);
    }
    app.update();
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().cached_meshes,
        1,
        "shared edge cache entry must stay alive while 1 consumer remains"
    );

    // Despawning the final consumer evicts the cached edge mesh cleanly.
    app.world_mut().despawn(entities[59]);
    app.update();
    assert_eq!(
        app.world().resource::<EdgeOverlayStats>().cached_meshes,
        0,
        "shared edge cache entry must evict once the last consumer despawns"
    );
}

#[test]
fn disabled_gpu_timestamps_counter_provenance_and_governor_integration() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<Mesh>()
        .init_resource::<DisplayToggles>()
        .init_resource::<StageInfo>()
        .init_resource::<RendererCounters>()
        .init_resource::<ViewQualityGovernor>()
        .add_systems(First, start_frame_timing_system)
        .add_systems(Last, collect_renderer_counters_system);
    install_gpu_timestamps(&mut app);
    install_render_telemetry(&mut app);

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(build_hard_seam_cube_mesh());
    for idx in 0..12 {
        app.world_mut().spawn((
            UsdPrimRef::new(format!("/World/Box_{idx:02}")),
            Mesh3d(mesh_handle.clone()),
            ViewVisibility::VISIBLE,
        ));
    }

    // Default QualityPolicy::Fixed with no benchmark/profiling demand keeps GPU timestamps disabled.
    app.update();
    assert!(
        !app.world()
            .resource::<GpuTimestampBridge>()
            .is_collection_enabled(),
        "disabled path must keep GPU timestamp bridge inert"
    );
    let fixed_gpu = app.world().resource::<GpuTimestampCollector>().snapshot();
    assert_eq!(
        fixed_gpu.availability,
        GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
        }
    );
    assert_eq!(
        fixed_gpu.collection_state,
        GpuTimingCollectionState::Disabled
    );
    assert_eq!(fixed_gpu.latest_gpu_duration_ms, None);

    {
        let fixed_counters = app.world().resource::<RendererCounters>();
        assert_eq!(fixed_counters.gpu_frame_duration_ms, None);
        assert_eq!(
            fixed_counters.draw_counter_status,
            CounterMeasurementStatus::Unavailable
        );
        assert_eq!(fixed_counters.submitted_draw_batches, None);
        assert_eq!(fixed_counters.submitted_triangles, None);
        assert_eq!(
            fixed_counters.entity_scan_status,
            CounterMeasurementStatus::EstimatedMainWorld
        );
        assert_eq!(fixed_counters.entity_scan_frame_age, 0);
        assert_eq!(fixed_counters.estimated_visible_mesh_entities, 12);
    }

    // Between entity-scan stride ticks, main-world scan provenance truthfully reports Stale.
    for _ in 0..3 {
        app.update();
    }
    {
        let aged_counters = app.world().resource::<RendererCounters>();
        assert_eq!(
            aged_counters.entity_scan_status,
            CounterMeasurementStatus::Stale
        );
        assert!(aged_counters.entity_scan_frame_age >= 1);
    }

    // Switching to QualityPolicy::Adaptive without RenderApp must stay truthful:
    // zero fabricated GPU timings, draw counters remain Unavailable, and governor
    // never guesses GPU-bound.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = QualityPolicy::Adaptive;
    for _ in 0..4 {
        app.update();
    }
    let adaptive_gpu = app.world().resource::<GpuTimestampCollector>().snapshot();
    assert_eq!(
        adaptive_gpu.availability,
        GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
        }
    );
    assert_eq!(adaptive_gpu.latest_gpu_duration_ms, None);
    assert_eq!(adaptive_gpu.median_gpu_ms, None);

    let adaptive_counters = app.world().resource::<RendererCounters>();
    assert_eq!(adaptive_counters.gpu_frame_duration_ms, None);
    assert_eq!(adaptive_counters.submitted_draw_batches, None);
    assert_eq!(
        adaptive_counters.draw_counter_status,
        CounterMeasurementStatus::Unavailable
    );

    let governor = app.world().resource::<ViewQualityGovernor>();
    assert!(
        !matches!(
            governor.bottleneck(),
            BottleneckKind::GpuGeometry | BottleneckKind::GpuPixel | BottleneckKind::GpuUnknown
        ),
        "governor must never misclassify GPU-bound without hardware GPU timestamps"
    );
}
