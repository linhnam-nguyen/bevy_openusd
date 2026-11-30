//! Bounded, revision-qualified rigid playback for the disposable cache preview.
//!
//! Only composed translation samples with constant affine basis are admitted.
//! All other time-varying properties continue through the canonical evaluator.
//! Geometry is referenced by immutable blob identity, not baked per frame.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use bevy::math::{DVec3, Mat4, Quat, Vec3};
use bevy::prelude::Transform;
use openusd::sdf;
use openusd::usd::{InterpolationType, Stage, TimeCode};
use openusd::vt::Value;
use openusd_schemas::geom::XformCache;
use serde::{Deserialize, Serialize};

use super::payload::SceneTimelineDomain;
use crate::cache::contract::{SceneCacheEntryKind, SceneCacheIndex};

const MAX_TRACKS: usize = 1024;
const MAX_TIMES: usize = 512;
const MAX_VALUES: usize = 65_536;
// The pinned OpenUSD interpolation implementation holds intervals below 1e-6.
// Reject such ambiguous intervals rather than approximating their semantics.
const MIN_SAMPLE_INTERVAL: f64 = 1e-6;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RigidScenePlayback {
    pub(crate) domain: SceneTimelineDomain,
    held: bool,
    times: Vec<f64>,
    tracks: Vec<RigidTrack>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct RigidTrack {
    path: String,
    geometry_blob: String,
    rotation: [f32; 4],
    scale: [f32; 3],
    translations: Vec<[f64; 3]>,
}

impl RigidScenePlayback {
    /// A complete, independently addressable pose set for a modest Scene.
    /// Times are effective composed stage times, including reference offsets.
    pub(crate) fn prepare(
        stage: &Stage,
        index: &SceneCacheIndex,
        domain: SceneTimelineDomain,
    ) -> Result<Option<Self>> {
        domain.validate()?;
        if domain.end_time_code <= domain.start_time_code {
            return Ok(None);
        }
        // The native Stage root applies a Z-up basis; managed Y-up wrappers
        // already contain their source normalization in the composed matrix.
        match stage.stage_metadata("upAxis")? {
            None => {}
            Some(Value::Token(axis)) if axis.as_str() == "Y" => {}
            _ => return Ok(None),
        }
        let mut mesh_paths = BTreeMap::new();
        for entry in &index.entries {
            let SceneCacheEntryKind::OwnedPrim { prim_path } = &entry.kind else {
                // Nested managed members are separate cache/placement domains.
                return Ok(None);
            };
            if entry.animation.is_some() {
                return Ok(None);
            }
            if let Some(geometry) = &entry.geometry {
                if !entry.cacheable
                    || entry.bounds.is_none()
                    || !entry.hierarchy.metadata_populated
                    || !entry.hierarchy.authored_visible
                    || mesh_paths
                        .insert(prim_path.clone(), geometry.blob_id.0.clone())
                        .is_some()
                {
                    return Ok(None);
                }
            }
        }
        if mesh_paths.is_empty() || mesh_paths.len() > MAX_TRACKS {
            return Ok(None);
        }
        let mut paths = Vec::new();
        stage.traverse(
            openusd::usd::PrimPredicate::new(
                openusd::usd::PrimStatus::ACTIVE.union(openusd::usd::PrimStatus::DEFINED),
                openusd::usd::PrimStatus::ABSTRACT,
            )
            .with_instance_proxies(true),
            |path: &sdf::Path| {
                paths.push(path.clone());
            },
        )?;
        let mut times = vec![domain.start_time_code, domain.end_time_code];
        let mut animated = false;
        let mut known_meshes = BTreeSet::new();
        for path in paths {
            let prim = stage.prim(path.clone())?;
            if prim.is_instance()? || prim.is_instance_proxy()? || !prim.is_loaded()? {
                return Ok(None);
            }
            // Value clips may introduce discontinuities beyond the composed
            // key union. They stay canonical until separately qualified.
            if prim.metadata::<Value>("clips")?.is_some() {
                return Ok(None);
            }
            let kind = prim.type_name()?;
            let kind = kind.as_ref().map(|name| name.as_str()).unwrap_or("");
            match kind {
                // Explicit Mesh is the qualified geometry route. Procedural
                // primitives stay canonical until their independent mesh-local
                // geometry and native projection have been qualified.
                "Mesh" => {
                    if !mesh_paths.contains_key(path.as_str()) {
                        return Ok(None);
                    }
                    known_meshes.insert(path.as_str().to_owned());
                }
                "" | "Xform" | "Scope" | "Material" | "Shader" | "NodeGraph" => {}
                _ => return Ok(None),
            }
            for attribute in prim.attributes()? {
                let samples = attribute.time_sample_times()?;
                if samples.is_empty() && !attribute.might_be_time_varying()? {
                    continue;
                }
                let attribute_path = attribute.path();
                let name = attribute_path
                    .as_str()
                    .rsplit_once('.')
                    .map(|(_, name)| name)
                    .unwrap_or("");
                if !(name == "xformOp:translate" || name.starts_with("xformOp:translate:"))
                    || samples.is_empty()
                    || samples.len() > MAX_TIMES
                {
                    return Ok(None);
                }
                for time in samples {
                    if !time.is_finite() {
                        return Ok(None);
                    }
                    match attribute.get_at::<Value>(TimeCode::new(time))? {
                        Some(Value::Vec3d(v))
                            if [v.x, v.y, v.z].into_iter().all(f64::is_finite) => {}
                        Some(Value::Vec3f(v))
                            if [v.x, v.y, v.z].into_iter().all(f32::is_finite) => {}
                        _ => return Ok(None),
                    }
                    times.push(time);
                }
                animated = true;
                // Bound work before the full key union is evaluated.
                if times.len() > MAX_VALUES {
                    return Ok(None);
                }
            }
        }
        if !animated || known_meshes.len() != mesh_paths.len() {
            return Ok(None);
        }
        times.sort_by(f64::total_cmp);
        times.dedup_by(|a, b| *a == *b);
        if times.len() > MAX_TIMES
            || times.len().saturating_mul(mesh_paths.len()) > MAX_VALUES
            || times.windows(2).any(|p| p[1] - p[0] < MIN_SAMPLE_INTERVAL)
        {
            return Ok(None);
        }
        let held = stage.interpolation() == InterpolationType::Held;
        let mut tracks: Vec<RigidTrack> = mesh_paths
            .into_iter()
            .map(|(path, geometry_blob)| RigidTrack {
                path,
                geometry_blob,
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
                translations: Vec::with_capacity(times.len()),
            })
            .collect();
        let mut xforms = XformCache::new(TimeCode::new(times[0]));
        let mut bases = Vec::with_capacity(tracks.len());
        for (sample, &time) in times.iter().enumerate() {
            xforms.set_time(TimeCode::new(time));
            for (index, track) in tracks.iter_mut().enumerate() {
                let prim = stage.prim(track.path.as_str())?;
                let matrix = xforms.local_to_world_transform(&prim)?.0;
                let Some((basis, translation, scale, rotation)) = decompose(matrix) else {
                    return Ok(None);
                };
                if sample == 0 {
                    bases.push(basis);
                    track.scale = scale;
                    track.rotation = rotation;
                } else if !matrix_close(&bases[index], &basis) {
                    return Ok(None);
                }
                track.translations.push(translation);
            }
        }
        if tracks
            .iter()
            .all(|track| track.translations.windows(2).all(|p| p[0] == p[1]))
        {
            return Ok(None);
        }
        let playback = Self {
            domain,
            held,
            times,
            tracks,
        };
        playback.validate()?;
        // Qualify representative interior samples against the same composed
        // OpenUSD world-transform evaluator, including the actual layer offsets.
        // This is a conservative extra check on the translation-only contract.
        for pair in playback.times.windows(2) {
            for fraction in [0.25, 0.5, 0.75] {
                let time = pair[0] + (pair[1] - pair[0]) * fraction;
                xforms.set_time(TimeCode::new(time));
                for track in &playback.tracks {
                    let prim = stage.prim(track.path.as_str())?;
                    let expected = xforms.local_to_world_transform(&prim)?.0;
                    let Some(actual) = playback.sample(&track.path, time) else {
                        return Ok(None);
                    };
                    let actual = Mat4::from_scale_rotation_translation(
                        actual.scale,
                        actual.rotation,
                        actual.translation,
                    )
                    .to_cols_array();
                    if !matrix_close(&expected.map(|v| v as f32), &actual) {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(playback))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.domain.validate()?;
        ensure!(
            self.domain.end_time_code > self.domain.start_time_code,
            "static rigid playback"
        );
        ensure!(
            (2..=MAX_TIMES).contains(&self.times.len()) && self.times.iter().all(|t| t.is_finite()),
            "invalid rigid sample count/time"
        );
        ensure!(
            self.times
                .windows(2)
                .all(|p| (p[1] - p[0]).is_finite() && p[1] - p[0] >= MIN_SAMPLE_INTERVAL),
            "unordered or ambiguous rigid samples"
        );
        ensure!(
            self.times[0] <= self.domain.start_time_code
                && *self.times.last().unwrap_or(&self.times[0]) >= self.domain.end_time_code,
            "rigid timeline not covered"
        );
        ensure!(
            !self.tracks.is_empty()
                && self.tracks.len() <= MAX_TRACKS
                && self.tracks.len().saturating_mul(self.times.len()) <= MAX_VALUES,
            "rigid track limit"
        );
        ensure!(
            self.tracks.windows(2).all(|p| p[0].path < p[1].path),
            "duplicate or unordered rigid bindings"
        );
        for track in &self.tracks {
            ensure!(
                track.path.starts_with('/') && !track.geometry_blob.is_empty(),
                "invalid rigid binding"
            );
            let rotation = Quat::from_array(track.rotation);
            ensure!(
                rotation.is_finite() && (rotation.length_squared() - 1.0).abs() <= 1e-4,
                "invalid rigid rotation"
            );
            ensure!(
                track.scale.iter().all(|v| v.is_finite() && *v > 0.0),
                "invalid rigid scale"
            );
            ensure!(
                track.translations.len() == self.times.len()
                    && track
                        .translations
                        .iter()
                        .flatten()
                        .all(|v| v.is_finite() && (*v as f32).is_finite()),
                "invalid rigid translations"
            );
        }
        Ok(())
    }

    pub(crate) fn track_count(&self) -> usize {
        self.tracks.len()
    }

    pub(crate) fn matches_geometry(&self, path: &str, blob: &str) -> bool {
        self.track(path)
            .is_some_and(|track| track.geometry_blob == blob)
    }

    /// Include the keys inside the playable domain and its two sampled endpoints.
    pub(crate) fn translation_bounds(&self, path: &str) -> Option<(Vec3, Vec3)> {
        let start = self.sample(path, self.domain.start_time_code)?.translation;
        let end = self.sample(path, self.domain.end_time_code)?.translation;
        let track = self.track(path)?;
        Some(
            self.times
                .iter()
                .zip(&track.translations)
                .filter(|(time, _)| {
                    **time >= self.domain.start_time_code && **time <= self.domain.end_time_code
                })
                .map(|(_, translation)| DVec3::from_array(*translation).as_vec3())
                .fold(
                    (start.min(end), start.max(end)),
                    |(min, max), translation| (min.min(translation), max.max(translation)),
                ),
        )
    }

    fn track(&self, path: &str) -> Option<&RigidTrack> {
        self.tracks
            .binary_search_by(|track| track.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.tracks[i])
    }

    /// Use Bevy's vector interpolation, not a second USD xform evaluator.
    /// The composed constant basis and all effective translation keys were
    /// already evaluated by OpenUSD at cache construction.
    pub(crate) fn sample(&self, path: &str, time: f64) -> Option<Transform> {
        if !time.is_finite() {
            return None;
        }
        let track = self.track(path)?;
        let hi = self.times.partition_point(|value| *value <= time);
        let translation = if hi == 0 {
            DVec3::from_array(*track.translations.first()?)
        } else if hi >= self.times.len() || self.held {
            DVec3::from_array(*track.translations.get(hi - 1)?)
        } else {
            let lo = hi - 1;
            let alpha = (time - self.times[lo]) / (self.times[hi] - self.times[lo]);
            DVec3::from_array(track.translations[lo])
                .lerp(DVec3::from_array(track.translations[hi]), alpha)
        }
        .as_vec3();
        translation.is_finite().then_some(Transform {
            translation,
            rotation: Quat::from_array(track.rotation),
            scale: Vec3::from_array(track.scale),
        })
    }
}

fn decompose(matrix: [f64; 16]) -> Option<([f32; 16], [f64; 3], [f32; 3], [f32; 4])> {
    if !matrix
        .iter()
        .all(|value| value.is_finite() && (*value as f32).is_finite())
    {
        return None;
    }
    let mut basis = matrix.map(|v| v as f32);
    let translation = [matrix[12], matrix[13], matrix[14]];
    basis[12..15].fill(0.0);
    let m = Mat4::from_cols_array(&basis);
    if m.determinant() <= 1e-6 {
        return None;
    }
    let (scale, rotation, shift) = m.to_scale_rotation_translation();
    if !scale.is_finite()
        || scale.min_element() <= 0.0
        || !rotation.is_finite()
        || !shift.is_finite()
    {
        return None;
    }
    let reconstructed =
        Mat4::from_scale_rotation_translation(scale, rotation, Vec3::ZERO).to_cols_array();
    if !matrix_close(&basis, &reconstructed) {
        return None;
    }
    Some((basis, translation, scale.to_array(), rotation.to_array()))
}

// A narrow f32 render-space tolerance, not a tolerance for USD authoring.
fn matrix_close(left: &[f32; 16], right: &[f32; 16]) -> bool {
    left.iter().zip(right).all(|(a, b)| {
        a.is_finite()
            && b.is_finite()
            && (a - b).abs() <= 1e-5 + 2.0 * f32::EPSILON * a.abs().max(b.abs())
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/project/cache/scene/rigid_playback_tests.rs"]
mod tests;
