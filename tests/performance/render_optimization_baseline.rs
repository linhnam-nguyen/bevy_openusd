//! Deterministic headless USD projection qualification baseline.
//!
//! Exercises representative repeated local-space geometry, native USD
//! `instanceable = true` prototype references, `PointInstancer` grids, matched
//! unique geometry, and a multi-layer composed BIM hierarchy with opaque and
//! transparent glazing materials plus shared textures. Measures nearest-rank
//! p50/p95/p99 latencies across at least 20 samples after warmup, verifies
//! falsifiable cache-deduplication and memory-reduction invariants, confirms
//! byte-for-byte canonical USD immutability via `blake3`, and optionally
//! exports a structured JSON report when `USDHUB_RENDER_BASELINE_OUT` is set.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use bevy::asset::{AssetId, Assets};
use bevy::image::Image;
use bevy::mesh::{Indices, Mesh, Mesh3d};
use bevy::pbr::StandardMaterial;
use bevy::prelude::{AlphaMode, App};
use serde::Serialize;
use tempfile::TempDir;
use usd_bevy::route::cache::ProjectionCache;
use usd_bevy::route::instancer::{PointInstancerStats, UsdInstanceId, UsdPointOccurrence};
use usd_bevy::route::material::{UsdMaterialCache, UsdTextureCache};
use usd_bevy::{LiveStage, PrimEntities, UsdPlugin, project_stage};

const GRID_ROWS: usize = 16;
const GRID_COLS: usize = 16;
const GRID_OCCURRENCES: usize = GRID_ROWS * GRID_COLS;
const WARMUP_SAMPLES: usize = 3;
const MEASURED_SAMPLES: usize = 20;
const DEBUG_WARMUP_SAMPLES: usize = 1;
const DEBUG_MEASURED_SAMPLES: usize = 3;

fn sample_counts() -> (usize, usize) {
    if cfg!(debug_assertions) && std::env::var_os("USDHUB_RENDER_BASELINE_OUT").is_none() {
        (DEBUG_WARMUP_SAMPLES, DEBUG_MEASURED_SAMPLES)
    } else {
        (WARMUP_SAMPLES, MEASURED_SAMPLES)
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct MaterialCacheSummary {
    lookups: u64,
    hits: u64,
    misses: u64,
    opaque_materials: usize,
    transparent_materials: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TextureCacheSummary {
    lookups: u64,
    hits: u64,
    misses: u64,
    decode_calls: u64,
    load_failures: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PointInstancerSummary {
    full_projects: u64,
    instance_spawns: u64,
    total_instances: usize,
    visible_instances: usize,
    invisible_instances: usize,
    distinct_prototype_indices: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct TruthfulGpuTimingSummary {
    availability: &'static str,
    collection_state: &'static str,
    sample_count: usize,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    p99_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct WorkloadBaselineRow {
    scene_kind: &'static str,
    prim_count: usize,
    mesh_entity_count: usize,
    unique_mesh_assets: usize,
    referenced_unique_mesh_assets: usize,
    estimated_mesh_cpu_bytes: u64,
    stage_open_latency: PercentileSummary,
    projection_latency: PercentileSummary,
    projection_cache: CacheCounterSummary,
    material_cache: MaterialCacheSummary,
    texture_cache: TextureCacheSummary,
    point_instancer: Option<PointInstancerSummary>,
    canonical_files_verified: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RepeatedVsUniqueComparison {
    occurrence_count: usize,
    repeated_unique_mesh_assets: usize,
    unique_unique_mesh_assets: usize,
    mesh_asset_reduction_ratio: f64,
    repeated_mesh_cpu_bytes: u64,
    unique_mesh_cpu_bytes: u64,
    mesh_cpu_bytes_reduction_ratio: f64,
    repeated_projection_p50_ms: f64,
    unique_projection_p50_ms: f64,
    projection_p50_speedup_ratio: f64,
    instanceable_mesh_cpu_bytes_reduction_ratio: f64,
    point_instancer_mesh_cpu_bytes_reduction_ratio: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct ProjectionBaselineReport {
    schema: &'static str,
    build_profile: &'static str,
    warmup_samples: usize,
    measured_samples: usize,
    gpu_timing: TruthfulGpuTimingSummary,
    workloads: Vec<WorkloadBaselineRow>,
    repeated_vs_unique: RepeatedVsUniqueComparison,
}

/// Computes the nearest-rank percentile for `pct` in `(0.0, 100.0]`.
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

/// Appends a deterministic multi-face local-space flanged BIM column mesh body
/// (24 vertices, 18 quads = 36 triangles across base plate, shaft, and cap).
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

/// Appends a deterministic axis-aligned box mesh in local space (8 vertices, 6 quads).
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

fn build_local_space_grid_usda(rows: usize, cols: usize, unique_geometry: bool) -> String {
    let mut out = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\ndef Xform \"World\" {\n\
         \x20   def Scope \"Materials\" {\n\
         \x20       def Material \"StructuralSteel\" {\n\
         \x20           token outputs:surface.connect = </World/Materials/StructuralSteel/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor = (0.38, 0.42, 0.47)\n\
         \x20               float inputs:metallic = 0.75\n\
         \x20               float inputs:roughness = 0.35\n\
         \x20               token outputs:surface\n\
         \x20           }\n\
         \x20       }\n\
         \x20   }\n",
    );

    let mut shared_mesh_body = String::new();
    append_flanged_column_mesh_fields(&mut shared_mesh_body, "        ", 0.45, 3.2, 0.45);

    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            let x = col as f64 * 4.0;
            let z = row as f64 * 4.0;
            let _ = writeln!(
                out,
                "    def Mesh \"Column_{row:02}_{col:02}\" (\n        prepend apiSchemas = [\"MaterialBindingAPI\"]\n    ) {{\n\
                 \x20       rel material:binding = </World/Materials/StructuralSteel>\n\
                 \x20       double3 xformOp:translate = ({x:.3}, 0.0, {z:.3})\n\
                 \x20       uniform token[] xformOpOrder = [\"xformOp:translate\"]"
            );
            if unique_geometry {
                let width = 0.40 + (idx % 16) as f32 * 0.015;
                let height = 3.0 + (idx as f32) * 0.008;
                let depth = 0.40 + (idx / 16) as f32 * 0.012;
                append_flanged_column_mesh_fields(&mut out, "        ", width, height, depth);
            } else {
                out.push_str(&shared_mesh_body);
            }
            out.push_str("    }\n");
        }
    }
    out.push_str("}\n");
    out
}

fn write_instanceable_prototype_scene(dir: &Path, rows: usize, cols: usize) -> Result<PathBuf> {
    let mut proto = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"ColumnPrototype\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\n\
         def Xform \"ColumnPrototype\" {\n\
         \x20   def Mesh \"Body\" (\n        prepend apiSchemas = [\"MaterialBindingAPI\"]\n    ) {\n\
         \x20       rel material:binding = </World/Materials/StructuralSteel>\n",
    );
    append_flanged_column_mesh_fields(&mut proto, "        ", 0.45, 3.2, 0.45);
    proto.push_str("    }\n}\n");
    fs::write(dir.join("column_prototype.usda"), proto)?;

    let mut root = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\n\
         def Xform \"World\" {\n\
         \x20   def Scope \"Materials\" {\n\
         \x20       def Material \"StructuralSteel\" {\n\
         \x20           token outputs:surface.connect = </World/Materials/StructuralSteel/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor = (0.38, 0.42, 0.47)\n\
         \x20               float inputs:metallic = 0.75\n\
         \x20               float inputs:roughness = 0.35\n\
         \x20               token outputs:surface\n\
         \x20           }\n\
         \x20       }\n\
         \x20   }\n",
    );

    for row in 0..rows {
        for col in 0..cols {
            let x = col as f64 * 4.0;
            let z = row as f64 * 4.0;
            let _ = writeln!(
                root,
                "    def Xform \"ColumnInst_{row:02}_{col:02}\" (\n\
                 \x20       instanceable = true\n\
                 \x20       prepend references = @./column_prototype.usda@</ColumnPrototype>\n\
                 \x20   ) {{\n\
                 \x20       double3 xformOp:translate = ({x:.3}, 0.0, {z:.3})\n\
                 \x20       uniform token[] xformOpOrder = [\"xformOp:translate\"]\n\
                 \x20   }}"
            );
        }
    }
    root.push_str("}\n");
    let root_path = dir.join("instanceable_grid.usda");
    fs::write(&root_path, root)?;
    Ok(root_path)
}

fn build_point_instancer_grid_usda(rows: usize, cols: usize) -> String {
    let mut out = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n    metersPerUnit = 1.0\n)\n\n\
         def Xform \"World\" {\n\
         \x20   def Scope \"Materials\" {\n\
         \x20       def Material \"StructuralSteel\" {\n\
         \x20           token outputs:surface.connect = </World/Materials/StructuralSteel/Surface.outputs:surface>\n\
         \x20           def Shader \"Surface\" {\n\
         \x20               uniform token info:id = \"UsdPreviewSurface\"\n\
         \x20               color3f inputs:diffuseColor = (0.38, 0.42, 0.47)\n\
         \x20               float inputs:metallic = 0.75\n\
         \x20               float inputs:roughness = 0.35\n\
         \x20               token outputs:surface\n\
         \x20           }\n\
         \x20       }\n\
         \x20   }\n\
         \x20   def Scope \"Prototypes\" {\n\
         \x20       def Xform \"ColumnProto\" {\n\
         \x20           def Mesh \"Body\" (\n                prepend apiSchemas = [\"MaterialBindingAPI\"]\n            ) {\n\
         \x20               rel material:binding = </World/Materials/StructuralSteel>\n",
    );
    append_flanged_column_mesh_fields(&mut out, "                ", 0.45, 3.2, 0.45);
    out.push_str(
        "            }\n\
         \x20       }\n\
         \x20       def Xform \"MullionProto\" {\n\
         \x20           def Mesh \"Body\" (\n                prepend apiSchemas = [\"MaterialBindingAPI\"]\n            ) {\n\
         \x20               rel material:binding = </World/Materials/StructuralSteel>\n",
    );
    append_box_mesh_fields(&mut out, "                ", 0.14, 3.2, 0.18);
    out.push_str("            }\n        }\n    }\n");

    let count = rows * cols;
    out.push_str(
        "    def PointInstancer \"StructuralGrid\" {\n\
         \x20       rel prototypes = [\n\
         \x20           </World/Prototypes/ColumnProto>,\n\
         \x20           </World/Prototypes/MullionProto>\n\
         \x20       ]\n",
    );

    out.push_str("        int[] protoIndices = [");
    for idx in 0..count {
        if idx > 0 {
            out.push_str(", ");
        }
        let proto = usize::from(idx % 4 == 3);
        let _ = write!(out, "{proto}");
    }
    out.push_str("]\n");

    out.push_str("        point3f[] positions = [");
    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            if idx > 0 {
                out.push_str(", ");
            }
            let x = col as f32 * 4.0;
            let z = row as f32 * 4.0;
            let _ = write!(out, "({x:.3}, 0.0, {z:.3})");
        }
    }
    out.push_str("]\n");

    out.push_str("        int64[] ids = [");
    for idx in 0..count {
        if idx > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{}", 1000 + idx);
    }
    out.push_str("]\n");
    out.push_str("        int64[] invisibleIds = [1005, 1042, 1111, 1200]\n");
    out.push_str("    }\n}\n");
    out
}

/// Builds a multi-file composed BIM scene with sublayers, referenced component
/// library layers, opaque and transparent glazing materials, a shared albedo
/// texture, and BIM custom attributes across 4 storeys (~300 prims).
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

        // Unique floor slab per storey (distinct overhang/thickness per level).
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

        // 4 unique perimeter walls per storey.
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

        // 25 repeated structural columns referencing components_lib.usda.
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

        // 16 repeated mullions referencing components_lib.usda.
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

        // 16 repeated transparent glazing panels referencing components_lib.usda.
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

        // 8 repeated interior doors referencing components_lib.usda.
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
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_path_buf();
            let bytes = fs::read(&path)
                .with_context(|| format!("read canonical file {}", path.display()))?;
            out.insert(rel, blake3::hash(&bytes));
        }
    }
    Ok(())
}

fn build_projection_app() -> App {
    let mut app = App::new();
    app.add_plugins(UsdPlugin);
    app.init_resource::<Assets<Mesh>>();
    app.init_resource::<Assets<Image>>();
    app.init_resource::<Assets<StandardMaterial>>();
    app.init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();
    app
}

fn measure_workload(
    scene_kind: &'static str,
    scene_dir: &Path,
    usda_path: &Path,
    warmup: usize,
    measured: usize,
    include_point_instancer: bool,
) -> Result<WorkloadBaselineRow> {
    let digests_before = snapshot_directory_digests(scene_dir)?;
    ensure!(
        !digests_before.is_empty(),
        "workload {scene_kind} must have canonical USD files on disk"
    );

    let stage_open_measured = measured;
    let mut stage_open_samples = Vec::with_capacity(stage_open_measured);
    let mut projection_samples = Vec::with_capacity(measured);

    // Measure stage open latency independently, then reuse the opened immutable
    // `LiveStage` across all measured projection runs.
    let mut live_stage = None;
    for open_run in 0..(warmup + stage_open_measured) {
        let open_started = Instant::now();
        let live = LiveStage::open_document(usda_path)
            .with_context(|| format!("open scene {scene_kind} at {}", usda_path.display()))?;
        let open_ms = open_started.elapsed().as_secs_f64() * 1000.0;
        if open_run >= warmup {
            stage_open_samples.push(open_ms);
        }
        live_stage = Some(live);
    }
    let live = live_stage.context("opened live stage")?;

    let mut prim_count = 0usize;
    let mut mesh_entity_count = 0usize;
    let mut unique_mesh_assets = 0usize;
    let mut referenced_unique_mesh_assets = 0usize;
    let mut estimated_mesh_cpu_bytes = 0u64;
    let mut projection_cache = CacheCounterSummary {
        lookups: 0,
        hits: 0,
        misses: 0,
    };
    let mut material_cache = MaterialCacheSummary {
        lookups: 0,
        hits: 0,
        misses: 0,
        opaque_materials: 0,
        transparent_materials: 0,
    };
    let mut texture_cache = TextureCacheSummary {
        lookups: 0,
        hits: 0,
        misses: 0,
        decode_calls: 0,
        load_failures: 0,
    };
    let mut point_instancer = None;

    let total_runs = warmup + measured;
    for run in 0..total_runs {
        let mut app = build_projection_app();
        let mut prim_entities = PrimEntities::default();
        let project_started = Instant::now();
        project_stage(app.world_mut(), &live, &mut prim_entities);
        let project_ms = project_started.elapsed().as_secs_f64() * 1000.0;

        if run >= warmup {
            projection_samples.push(project_ms);
        }

        if run + 1 == total_runs {
            prim_count = prim_entities.len();
            let mut mesh_query = app.world_mut().query::<&Mesh3d>();
            let mut referenced_ids = HashSet::<AssetId<Mesh>>::new();
            let mut entities = 0usize;
            for mesh in mesh_query.iter(app.world()) {
                entities += 1;
                referenced_ids.insert(mesh.0.id());
            }
            mesh_entity_count = entities;
            referenced_unique_mesh_assets = referenced_ids.len();

            let meshes = app.world().resource::<Assets<Mesh>>();
            unique_mesh_assets = meshes.len();
            estimated_mesh_cpu_bytes = total_mesh_assets_cpu_bytes(meshes);

            let proj_stats = app.world().resource::<ProjectionCache>().stats();
            projection_cache = CacheCounterSummary {
                lookups: proj_stats.lookups,
                hits: proj_stats.hits,
                misses: proj_stats.misses,
            };

            let mat_stats = app.world().resource::<UsdMaterialCache>().stats();
            let materials = app.world().resource::<Assets<StandardMaterial>>();
            let opaque_materials = materials
                .iter()
                .filter(|(_, material)| matches!(material.alpha_mode, AlphaMode::Opaque))
                .count();
            let transparent_materials = materials
                .iter()
                .filter(|(_, material)| !matches!(material.alpha_mode, AlphaMode::Opaque))
                .count();
            material_cache = MaterialCacheSummary {
                lookups: mat_stats.lookups,
                hits: mat_stats.hits,
                misses: mat_stats.misses,
                opaque_materials,
                transparent_materials,
            };

            let tex_stats = app.world().resource::<UsdTextureCache>().stats();
            texture_cache = TextureCacheSummary {
                lookups: tex_stats.lookups,
                hits: tex_stats.hits,
                misses: tex_stats.misses,
                decode_calls: tex_stats.decode_calls,
                load_failures: tex_stats.load_failures,
            };

            if include_point_instancer {
                let stats = *app.world().resource::<PointInstancerStats>();
                let mut instance_query = app
                    .world_mut()
                    .query::<(&UsdInstanceId, &UsdPointOccurrence)>();
                let mut total_instances = 0usize;
                let mut visible_instances = 0usize;
                let mut invisible_instances = 0usize;
                let mut proto_indices = HashSet::new();
                for (id, occurrence) in instance_query.iter(app.world()) {
                    total_instances += 1;
                    if occurrence.masked {
                        invisible_instances += 1;
                    } else {
                        visible_instances += 1;
                        proto_indices.insert(id.prototype_index);
                    }
                }
                point_instancer = Some(PointInstancerSummary {
                    full_projects: stats.full_projects,
                    instance_spawns: stats.instance_spawns,
                    total_instances,
                    visible_instances,
                    invisible_instances,
                    distinct_prototype_indices: proto_indices.len(),
                });
            }
        }
    }

    let digests_after = snapshot_directory_digests(scene_dir)?;
    ensure!(
        digests_before == digests_after,
        "canonical USD files for {scene_kind} were mutated during profiling"
    );

    Ok(WorkloadBaselineRow {
        scene_kind,
        prim_count,
        mesh_entity_count,
        unique_mesh_assets,
        referenced_unique_mesh_assets,
        estimated_mesh_cpu_bytes,
        stage_open_latency: summarize_nearest_rank(&stage_open_samples)
            .context("stage open percentile summary")?,
        projection_latency: summarize_nearest_rank(&projection_samples)
            .context("projection percentile summary")?,
        projection_cache,
        material_cache,
        texture_cache,
        point_instancer,
        canonical_files_verified: digests_after.len(),
    })
}

fn export_report_if_requested(report: &ProjectionBaselineReport) -> Result<()> {
    let Ok(output_path) = std::env::var("USDHUB_RENDER_BASELINE_OUT") else {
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
    let json = serde_json::to_string_pretty(report)?;
    fs::write(&path, json)
        .with_context(|| format!("write projection baseline report to {}", path.display()))?;
    Ok(())
}

#[test]
fn nearest_rank_percentile_matches_exact_boundaries() {
    let values: Vec<f64> = (1..=100).map(|n| n as f64).collect();
    assert_eq!(nearest_rank_percentile(&values, 50.0), Some(50.0));
    assert_eq!(nearest_rank_percentile(&values, 95.0), Some(95.0));
    assert_eq!(nearest_rank_percentile(&values, 99.0), Some(99.0));
    assert_eq!(nearest_rank_percentile(&[], 50.0), None);
    assert_eq!(nearest_rank_percentile(&values, 0.0), None);
    assert_eq!(nearest_rank_percentile(&values, 101.0), None);

    // 20 strictly ordered samples yield distinct nearest-rank p50, p95, and p99 values.
    let twenty: Vec<f64> = (1..=20).map(|n| n as f64).collect();
    let summary = summarize_nearest_rank(&twenty).expect("20-sample summary");
    assert_eq!(summary.p50_ms, 10.0);
    assert_eq!(summary.p95_ms, 19.0);
    assert_eq!(summary.p99_ms, 20.0);
    assert!(summary.p50_ms < summary.p95_ms && summary.p95_ms < summary.p99_ms);
}

#[test]
fn representative_projection_workloads_verify_deduplication_and_canonical_usd_immutability()
-> Result<()> {
    let (warmup_samples, measured_samples) = sample_counts();
    let repeated_dir = TempDir::new()?;
    let repeated_path = repeated_dir.path().join("repeated_local_space.usda");
    fs::write(
        &repeated_path,
        build_local_space_grid_usda(GRID_ROWS, GRID_COLS, false),
    )?;

    let unique_dir = TempDir::new()?;
    let unique_path = unique_dir.path().join("unique_geometry.usda");
    fs::write(
        &unique_path,
        build_local_space_grid_usda(GRID_ROWS, GRID_COLS, true),
    )?;

    let instanceable_dir = TempDir::new()?;
    let instanceable_path =
        write_instanceable_prototype_scene(instanceable_dir.path(), GRID_ROWS, GRID_COLS)?;

    let instancer_dir = TempDir::new()?;
    let instancer_path = instancer_dir.path().join("point_instancer_grid.usda");
    fs::write(
        &instancer_path,
        build_point_instancer_grid_usda(GRID_ROWS, GRID_COLS),
    )?;

    let bim_dir = TempDir::new()?;
    let bim_path = write_composed_bim_scene(bim_dir.path())?;

    let repeated = measure_workload(
        "repeated_local_space",
        repeated_dir.path(),
        &repeated_path,
        warmup_samples,
        measured_samples,
        false,
    )?;
    let unique = measure_workload(
        "unique_geometry",
        unique_dir.path(),
        &unique_path,
        warmup_samples,
        measured_samples,
        false,
    )?;
    let instanceable = measure_workload(
        "instanceable_prototypes",
        instanceable_dir.path(),
        &instanceable_path,
        warmup_samples,
        measured_samples,
        false,
    )?;
    let point_instancer = measure_workload(
        "point_instancer_grid",
        instancer_dir.path(),
        &instancer_path,
        warmup_samples,
        measured_samples,
        true,
    )?;
    let composed_bim = measure_workload(
        "composed_bim",
        bim_dir.path(),
        &bim_path,
        warmup_samples,
        measured_samples,
        false,
    )?;

    // 1. Falsifiable repeated local-space deduplication invariants.
    assert_eq!(repeated.mesh_entity_count, GRID_OCCURRENCES);
    assert_eq!(
        repeated.unique_mesh_assets, 1,
        "shared local-space columns must collapse to a single Mesh asset"
    );
    assert!(
        repeated.projection_cache.hits >= (GRID_OCCURRENCES - 1) as u64,
        "shared local-space columns must produce {} cache hits",
        GRID_OCCURRENCES - 1
    );
    assert_eq!(repeated.projection_cache.misses, 1);
    assert_eq!(repeated.material_cache.misses, 1);
    assert!(repeated.material_cache.hits >= (GRID_OCCURRENCES - 1) as u64);

    // 2. Falsifiable matched unique-geometry baseline invariants.
    assert_eq!(unique.mesh_entity_count, GRID_OCCURRENCES);
    assert_eq!(
        unique.unique_mesh_assets, GRID_OCCURRENCES,
        "distinct local-space columns must allocate one unique Mesh asset per occurrence"
    );
    assert_eq!(unique.projection_cache.hits, 0);
    assert_eq!(unique.projection_cache.misses, GRID_OCCURRENCES as u64);
    assert!(
        unique.estimated_mesh_cpu_bytes > repeated.estimated_mesh_cpu_bytes * 100,
        "unique geometry CPU mesh memory ({}) must vastly exceed repeated local-space ({})",
        unique.estimated_mesh_cpu_bytes,
        repeated.estimated_mesh_cpu_bytes
    );

    // 3. Companion USD instanceable = true prototype-reference deduplication invariants.
    assert_eq!(instanceable.mesh_entity_count, GRID_OCCURRENCES);
    assert!(
        instanceable.unique_mesh_assets <= 2 && instanceable.unique_mesh_assets < GRID_OCCURRENCES,
        "instanceable prototype references must share mesh assets (got {})",
        instanceable.unique_mesh_assets
    );
    assert!(
        instanceable.projection_cache.hits >= (GRID_OCCURRENCES - 1) as u64,
        "instanceable prototype references must hit ProjectionCache"
    );
    assert!(
        instanceable.estimated_mesh_cpu_bytes * 50 < unique.estimated_mesh_cpu_bytes,
        "instanceable prototype CPU bytes ({}) must stay far below unique geometry ({})",
        instanceable.estimated_mesh_cpu_bytes,
        unique.estimated_mesh_cpu_bytes
    );

    // 4. Companion PointInstancer deduplication and visibility invariants.
    let instancer_stats = point_instancer
        .point_instancer
        .as_ref()
        .context("point instancer summary present")?;
    assert_eq!(instancer_stats.full_projects, 1);
    assert_eq!(instancer_stats.total_instances, GRID_OCCURRENCES);
    assert_eq!(instancer_stats.invisible_instances, 4);
    assert_eq!(instancer_stats.visible_instances, GRID_OCCURRENCES - 4);
    assert_eq!(instancer_stats.distinct_prototype_indices, 2);
    assert!(
        instancer_stats.instance_spawns as usize >= GRID_OCCURRENCES - 4,
        "PointInstancer must spawn visible instances"
    );
    assert!(
        point_instancer.unique_mesh_assets <= 4,
        "PointInstancer must reuse its 2 prototype meshes instead of allocating per instance"
    );
    assert!(
        point_instancer.estimated_mesh_cpu_bytes * 50 < unique.estimated_mesh_cpu_bytes,
        "PointInstancer CPU mesh bytes must stay far below unique geometry"
    );

    // 5. Large composed multi-layer BIM scene invariants.
    assert!(
        (240..=400).contains(&composed_bim.prim_count),
        "composed BIM scene should contain 240..=400 prims (got {})",
        composed_bim.prim_count
    );
    assert_eq!(composed_bim.mesh_entity_count, 280);
    assert!(
        composed_bim.unique_mesh_assets < 32,
        "composed BIM repeated columns/mullions/glazing/doors must deduplicate heavily (got {} assets for {} entities)",
        composed_bim.unique_mesh_assets,
        composed_bim.mesh_entity_count
    );
    assert!(composed_bim.projection_cache.hits >= 250);
    assert!(
        composed_bim.material_cache.opaque_materials >= 3,
        "composed BIM must project opaque structural/concrete/cladding/door materials"
    );
    assert!(
        composed_bim.material_cache.transparent_materials >= 1,
        "composed BIM must project transparent curtain-wall glazing material"
    );
    assert!(composed_bim.material_cache.hits >= 250);
    assert_eq!(
        composed_bim.texture_cache.load_failures, 0,
        "shared albedo texture must load without failure"
    );
    assert!(composed_bim.texture_cache.misses >= 1);
    assert!(composed_bim.texture_cache.hits >= 1);
    assert_eq!(composed_bim.canonical_files_verified, 5);

    let comparison = RepeatedVsUniqueComparison {
        occurrence_count: GRID_OCCURRENCES,
        repeated_unique_mesh_assets: repeated.unique_mesh_assets,
        unique_unique_mesh_assets: unique.unique_mesh_assets,
        mesh_asset_reduction_ratio: unique.unique_mesh_assets as f64
            / repeated.unique_mesh_assets.max(1) as f64,
        repeated_mesh_cpu_bytes: repeated.estimated_mesh_cpu_bytes,
        unique_mesh_cpu_bytes: unique.estimated_mesh_cpu_bytes,
        mesh_cpu_bytes_reduction_ratio: unique.estimated_mesh_cpu_bytes as f64
            / repeated.estimated_mesh_cpu_bytes.max(1) as f64,
        repeated_projection_p50_ms: repeated.projection_latency.p50_ms,
        unique_projection_p50_ms: unique.projection_latency.p50_ms,
        projection_p50_speedup_ratio: unique.projection_latency.p50_ms
            / repeated.projection_latency.p50_ms.max(1.0e-6),
        instanceable_mesh_cpu_bytes_reduction_ratio: unique.estimated_mesh_cpu_bytes as f64
            / instanceable.estimated_mesh_cpu_bytes.max(1) as f64,
        point_instancer_mesh_cpu_bytes_reduction_ratio: unique.estimated_mesh_cpu_bytes as f64
            / point_instancer.estimated_mesh_cpu_bytes.max(1) as f64,
    };

    let report = ProjectionBaselineReport {
        schema: "usdhub.render_projection_baseline.v2",
        build_profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        warmup_samples,
        measured_samples,
        gpu_timing: TruthfulGpuTimingSummary {
            availability: "unavailable_render_device_unavailable",
            collection_state: "disabled",
            sample_count: 0,
            p50_ms: None,
            p95_ms: None,
            p99_ms: None,
        },
        workloads: vec![
            repeated,
            unique,
            instanceable,
            point_instancer,
            composed_bim,
        ],
        repeated_vs_unique: comparison,
    };

    let serialized = serde_json::to_string(&report)?;
    ensure!(serialized.contains("repeated_local_space"));
    ensure!(serialized.contains("unique_geometry"));
    ensure!(serialized.contains("instanceable_prototypes"));
    ensure!(serialized.contains("point_instancer_grid"));
    ensure!(serialized.contains("composed_bim"));
    export_report_if_requested(&report)?;

    println!(
        "[render-projection-baseline] profile={} samples={} asset_reduction={:.1}x cpu_bytes_reduction={:.1}x p50_speedup={:.2}x",
        report.build_profile,
        report.measured_samples,
        report.repeated_vs_unique.mesh_asset_reduction_ratio,
        report.repeated_vs_unique.mesh_cpu_bytes_reduction_ratio,
        report.repeated_vs_unique.projection_p50_speedup_ratio,
    );
    for row in &report.workloads {
        println!(
            "  {:<24} prims={:<4} mesh_entities={:<4} unique_meshes={:<4} mesh_cpu_bytes={:<8} open_p50={:.3}ms proj_p50={:.3}ms proj_p95={:.3}ms proj_p99={:.3}ms cache_hits={}/{}",
            row.scene_kind,
            row.prim_count,
            row.mesh_entity_count,
            row.unique_mesh_assets,
            row.estimated_mesh_cpu_bytes,
            row.stage_open_latency.p50_ms,
            row.projection_latency.p50_ms,
            row.projection_latency.p95_ms,
            row.projection_latency.p99_ms,
            row.projection_cache.hits,
            row.projection_cache.lookups,
        );
    }
    Ok(())
}
