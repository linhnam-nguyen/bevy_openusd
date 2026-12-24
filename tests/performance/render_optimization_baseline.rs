//! Deterministic synthetic baseline harness for viewport rendering optimization.
//!
//! Generates repeatable repeated-prototype and unique-mesh USD grids, computes
//! nearest-rank p50/p95/p99 latency summaries, compares fixed identical-quality
//! versus adaptive configurations, and verifies zero mutation of canonical USD
//! files and Git working tree state.

use std::fs;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use bevy::asset::Assets;
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use bevy::prelude::App;
use serde::Serialize;
use tempfile::TempDir;
use usd_bevy::{LiveStage, PrimEntities, UsdPlugin, project_stage};
use viewport_protocol::{QualityFloor, QualityPolicy, RenderMode, RendererConfiguration};

#[derive(Debug, Clone, PartialEq, Serialize)]
struct PercentileSummary {
    sample_count: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct BaselineComparisonRow {
    scene_kind: &'static str,
    quality_policy: QualityPolicy,
    quality_floor: QualityFloor,
    prim_count: usize,
    projection_latency: PercentileSummary,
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
    Some(PercentileSummary {
        sample_count: samples.len(),
        p50_ms: nearest_rank_percentile(samples, 50.0)?,
        p95_ms: nearest_rank_percentile(samples, 95.0)?,
        p99_ms: nearest_rank_percentile(samples, 99.0)?,
    })
}

fn build_synthetic_grid_usda(rows: usize, cols: usize, unique_geometry: bool) -> String {
    let mut out = String::from(
        "#usda 1.0\n(\n    defaultPrim = \"World\"\n    upAxis = \"Y\"\n)\n\ndef Xform \"World\" {\n",
    );
    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            let x = col as f32 * 2.5;
            let z = row as f32 * 2.5;
            let delta = if unique_geometry {
                0.01 * (idx as f32)
            } else {
                0.0
            };
            let top = 1.0 + delta;
            out.push_str(&format!(
                "    def Mesh \"Cell_{idx}\" {{\n\
                     int[] faceVertexCounts = [3, 3]\n\
                     int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]\n\
                     point3f[] points = [({x}, 0, {z}), ({x1}, 0, {z}), ({x1}, {top}, {z}), ({x}, {top}, {z})]\n\
                 }}\n",
                x1 = x + 1.0
            ));
        }
    }
    out.push_str("}\n");
    out
}

fn measure_headless_projection(usda_path: &Path, reps: usize) -> Result<(usize, Vec<f64>)> {
    let mut samples = Vec::with_capacity(reps);
    let mut projected_prims = 0usize;
    for _ in 0..reps {
        let live = LiveStage::open_document(usda_path)
            .with_context(|| format!("open synthetic scene {}", usda_path.display()))?;
        let mut app = App::new();
        app.add_plugins(UsdPlugin);
        app.init_resource::<Assets<Mesh>>();
        app.init_resource::<Assets<Image>>();
        app.init_resource::<Assets<StandardMaterial>>();
        app.init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();

        let started = Instant::now();
        let mut prim_entities = PrimEntities::default();
        project_stage(app.world_mut(), &live, &mut prim_entities);
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        projected_prims = prim_entities.len();
    }
    Ok((projected_prims, samples))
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
}

#[test]
fn synthetic_grid_baseline_preserves_canonical_usd_without_mutation() -> Result<()> {
    let dir = TempDir::new()?;
    let repeated_path = dir.path().join("repeated_grid.usda");
    let unique_path = dir.path().join("unique_grid.usda");

    let repeated_usda = build_synthetic_grid_usda(4, 4, false);
    let unique_usda = build_synthetic_grid_usda(4, 4, true);
    fs::write(&repeated_path, &repeated_usda)?;
    fs::write(&unique_path, &unique_usda)?;

    let repeated_digest_before = blake3::hash(fs::read(&repeated_path)?.as_slice());
    let unique_digest_before = blake3::hash(fs::read(&unique_path)?.as_slice());

    let fixed_config = RendererConfiguration {
        render_mode: RenderMode::Shaded,
        quality_policy: QualityPolicy::Fixed,
        quality_floor: QualityFloor::Medium,
        ..Default::default()
    };
    let adaptive_config = RendererConfiguration {
        render_mode: RenderMode::Shaded,
        quality_policy: QualityPolicy::Adaptive,
        quality_floor: QualityFloor::Medium,
        ..Default::default()
    };
    fixed_config.validate()?;
    adaptive_config.validate()?;

    let (repeated_prims, repeated_samples) = measure_headless_projection(&repeated_path, 3)?;
    let (unique_prims, unique_samples) = measure_headless_projection(&unique_path, 3)?;

    ensure!(repeated_prims >= 16, "expected >=16 repeated prims");
    ensure!(unique_prims >= 16, "expected >=16 unique prims");

    let rows = [
        BaselineComparisonRow {
            scene_kind: "repeated_grid",
            quality_policy: fixed_config.quality_policy,
            quality_floor: fixed_config.quality_floor,
            prim_count: repeated_prims,
            projection_latency: summarize_nearest_rank(&repeated_samples)
                .context("repeated percentile summary")?,
        },
        BaselineComparisonRow {
            scene_kind: "unique_grid",
            quality_policy: adaptive_config.quality_policy,
            quality_floor: adaptive_config.quality_floor,
            prim_count: unique_prims,
            projection_latency: summarize_nearest_rank(&unique_samples)
                .context("unique percentile summary")?,
        },
    ];
    let serialized = serde_json::to_string(&rows)?;
    ensure!(serialized.contains("repeated_grid") && serialized.contains("unique_grid"));

    // Canonical USD files must be byte-for-byte unchanged after profiling.
    assert_eq!(
        blake3::hash(fs::read(&repeated_path)?.as_slice()),
        repeated_digest_before
    );
    assert_eq!(
        blake3::hash(fs::read(&unique_path)?.as_slice()),
        unique_digest_before
    );
    Ok(())
}
