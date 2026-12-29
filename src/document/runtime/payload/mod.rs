//! Versioned, renderer-neutral material and texture payloads.
//!
//! These values are produced from the existing USD -> Bevy material route by
//! the application adapter.  They deliberately contain no Bevy handles or
//! filesystem paths.  Texture interpretation is part of the payload bytes so
//! identical source pixels used as color data and linear data get different
//! content addresses.

use std::collections::{BTreeMap, HashSet};

use bevy::asset::Assets;
use bevy::ecs::hierarchy::Children;
use bevy::image::Image;
use bevy::pbr::StandardMaterial;
use bevy::prelude::World;
use serde::{Deserialize, Serialize};
use usd_bevy::route::material::{MaterialProjectionStatus, ProjectedSourceMaterial};
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use usd_model::BlobId;

mod codec;
mod texture_codec;
use codec::{collect_material_textures, runtime_alpha_mode};
pub(crate) use texture_codec::{MAX_TEXTURE_BLOB_BYTES, RuntimeTexturePayload};

pub(crate) const RUNTIME_TEXTURE_VERSION: u16 = 2;
// V2: authored geometry sidedness and opacityThreshold interpretation.
pub(crate) const RUNTIME_MATERIAL_VERSION: u16 = 2;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeTextureColorSpace {
    Srgb,
    Linear,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RuntimeTextureBlob {
    pub(crate) version: u16,
    pub(crate) color_space: RuntimeTextureColorSpace,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba8: Vec<u8>,
}

impl RuntimeTextureBlob {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == 1,
            "unsupported legacy runtime texture blob version {}",
            self.version
        );
        anyhow::ensure!(
            self.width > 0 && self.height > 0,
            "runtime texture has no extent"
        );
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("runtime texture extent overflows byte count"))?;
        anyhow::ensure!(
            self.rgba8.len() == expected,
            "runtime texture has {} bytes, expected {}",
            self.rgba8.len(),
            expected
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeAlphaMode {
    Opaque,
    Mask { cutoff: f32 },
    Blend,
    Premultiplied,
    AlphaToCoverage,
    Add,
    Multiply,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct RuntimeMaterialTextures {
    pub(crate) base_color: Option<String>,
    pub(crate) normal: Option<String>,
    pub(crate) metallic_roughness: Option<String>,
    pub(crate) emissive: Option<String>,
    pub(crate) occlusion: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RuntimeMaterialBlob {
    pub(crate) version: u16,
    pub(crate) base_color: [f32; 4],
    pub(crate) emissive: [f32; 4],
    pub(crate) perceptual_roughness: f32,
    pub(crate) metallic: f32,
    pub(crate) ior: f32,
    pub(crate) alpha_mode: RuntimeAlphaMode,
    pub(crate) double_sided: bool,
    pub(crate) unlit: bool,
    pub(crate) uv_transform: [[f32; 2]; 3],
    pub(crate) textures: RuntimeMaterialTextures,
}

impl RuntimeMaterialBlob {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == RUNTIME_MATERIAL_VERSION,
            "unsupported runtime material blob version {}",
            self.version
        );
        anyhow::ensure!(
            self.base_color
                .iter()
                .chain(self.emissive.iter())
                .all(|value| value.is_finite())
                && self.perceptual_roughness.is_finite()
                && self.metallic.is_finite()
                && self.ior.is_finite()
                && self
                    .uv_transform
                    .iter()
                    .flatten()
                    .all(|value| value.is_finite()),
            "runtime material contains a non-finite value"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparedRuntimeBlob {
    pub(crate) blob_id: BlobId,
    pub(crate) bytes: Vec<u8>,
}

/// Payloads prepared from one complete projected snapshot.
#[derive(Clone, Debug)]
pub(crate) struct PreparedRuntimePayloads {
    pub(crate) material_by_entity: BTreeMap<String, String>,
    pub(crate) materials: Vec<PreparedRuntimeBlob>,
    pub(crate) textures: Vec<PreparedRuntimeBlob>,
    pub(crate) complete: bool,
}

impl Default for PreparedRuntimePayloads {
    fn default() -> Self {
        Self {
            material_by_entity: BTreeMap::new(),
            materials: Vec::new(),
            textures: Vec::new(),
            complete: true,
        }
    }
}

/// Capture material and texture assets after the existing USD material route
/// has decoded them. Unsupported image layouts intentionally omit the
/// material from this cache batch so the source projection remains the safe
/// fallback.
pub(crate) fn prepare_runtime_payloads(
    world: &mut World,
    snapshot: &usd_model::SemanticSnapshot,
) -> PreparedRuntimePayloads {
    prepare_runtime_payloads_with_filter(world, snapshot, |_| true)
}

/// Capture authored materials for an explicit Scene-owned path set after the
/// normal USD material route has projected those paths.
pub(crate) fn prepare_runtime_payloads_for_paths(
    world: &mut World,
    paths: &[String],
) -> PreparedRuntimePayloads {
    let snapshot_paths = paths.iter().map(String::as_str).collect::<HashSet<_>>();
    prepare_runtime_payloads_with_path_set(world, &snapshot_paths, |_| true)
}

/// Capture only authored material bindings for a canonical Stage warm.
///
/// The normal route attaches one shared fallback material to unbound meshes;
/// that presentation asset is not a source material conversion and must not
/// become a persistent material seed that the material route cannot consume.
pub(crate) fn prepare_runtime_payloads_for_stage(
    world: &mut World,
    stage: &openusd::usd::Stage,
    snapshot: &usd_model::SemanticSnapshot,
) -> PreparedRuntimePayloads {
    let provenance = world
        .get_resource::<usd_bevy::route::material::MaterialProjectionProvenance>()
        .cloned();
    prepare_runtime_payloads_with_filter(world, snapshot, |path| {
        let Ok(path) = openusd::sdf::path(path) else {
            return false;
        };
        let has_binding = matches!(
            usd_bevy::read::shade::read_material_binding(stage, &path),
            Ok(Some(_))
        ) || stage.prim(path.clone()).ok().is_some_and(|prim| {
            prim.child_names().ok().into_iter().flatten().any(|child| {
                path.append_path(child.as_str())
                    .ok()
                    .and_then(|child_path| {
                        let child_prim = stage.prim(child_path.clone()).ok()?;
                        (child_prim.type_name().ok().flatten().as_deref() == Some("GeomSubset"))
                            .then(|| {
                                matches!(
                                    usd_bevy::read::shade::read_material_binding(
                                        stage,
                                        &child_path
                                    ),
                                    Ok(Some(_))
                                )
                            })
                    })
                    .unwrap_or(false)
            })
        });
        has_binding
            && provenance.as_ref().is_some_and(|provenance| {
                provenance.status(path.as_str())
                    == Some(usd_bevy::route::material::MaterialProjectionStatus::AuthoredConversion)
            })
    })
}

fn prepare_runtime_payloads_with_filter<F: Fn(&str) -> bool>(
    world: &mut World,
    snapshot: &usd_model::SemanticSnapshot,
    include: F,
) -> PreparedRuntimePayloads {
    let snapshot_paths = snapshot
        .entities
        .values()
        .map(|entity| entity.prim_path.as_str())
        .collect::<HashSet<_>>();
    prepare_runtime_payloads_with_path_set(world, &snapshot_paths, include)
}

fn prepare_runtime_payloads_with_path_set<F: Fn(&str) -> bool>(
    world: &mut World,
    snapshot_paths: &HashSet<&str>,
    include: F,
) -> PreparedRuntimePayloads {
    let provenance = world
        .get_resource::<usd_bevy::route::material::MaterialProjectionProvenance>()
        .cloned();
    // Every entry point serializes the authored projection, not the current
    // camera material. In particular a clipped entity need not have a
    // MeshMaterial3d<StandardMaterial> at all.
    let (bindings, missing_source) = {
        let mut subset_parts = world.query_filtered::<(), bevy::prelude::With<UsdMeshSubsetPart>>();
        let mut query = world.query::<(
            &UsdPrimRef,
            Option<&ProjectedSourceMaterial>,
            Option<&Children>,
        )>();
        let mut bindings = Vec::new();
        let mut missing_source = false;
        for (prim, source, children) in query.iter(world) {
            if !snapshot_paths.contains(prim.path.as_str()) || !include(prim.path.as_str()) {
                continue;
            }
            // Multi-material split meshes delegate rendering and material
            // ownership to UsdMeshSubsetPart children; keep their source
            // projection authoritative without emitting a single-material seed.
            let has_split_subsets = children.is_some_and(|children| {
                children
                    .iter()
                    .any(|&child| subset_parts.get(world, child).is_ok())
            });
            if has_split_subsets {
                continue;
            }
            if let Some(provenance) = &provenance {
                if provenance.status(prim.path.as_str())
                    != Some(MaterialProjectionStatus::AuthoredConversion)
                {
                    continue;
                }
                if source.is_none() {
                    // A known authored conversion without its source handle
                    // cannot produce a complete authoritative payload.
                    missing_source = true;
                }
            }
            if let Some(source) = source {
                bindings.push((prim.path.clone(), source.0.clone()));
            }
        }
        (bindings, missing_source)
    };
    let Some(materials) = world.get_resource::<Assets<StandardMaterial>>() else {
        return PreparedRuntimePayloads {
            complete: bindings.is_empty() && !missing_source,
            ..Default::default()
        };
    };
    let Some(images) = world.get_resource::<Assets<Image>>() else {
        return PreparedRuntimePayloads {
            complete: bindings.is_empty() && !missing_source,
            ..Default::default()
        };
    };

    let usd_textures = world.get_resource::<usd_bevy::route::material::UsdTextureCache>();
    let mut prepared = PreparedRuntimePayloads {
        complete: !missing_source,
        ..Default::default()
    };
    for (entity_path, handle) in bindings {
        let Some(material) = materials.get(&handle) else {
            prepared.complete = false;
            continue;
        };
        let Some((textures, texture_payloads)) =
            collect_material_textures(material, images, usd_textures)
        else {
            prepared.complete = false;
            continue;
        };
        let descriptor = RuntimeMaterialBlob {
            version: RUNTIME_MATERIAL_VERSION,
            base_color: {
                let color = material.base_color.to_srgba();
                [color.red, color.green, color.blue, color.alpha]
            },
            emissive: [
                material.emissive.red,
                material.emissive.green,
                material.emissive.blue,
                material.emissive.alpha,
            ],
            perceptual_roughness: material.perceptual_roughness,
            metallic: material.metallic,
            ior: material.ior,
            alpha_mode: runtime_alpha_mode(material.alpha_mode),
            double_sided: material.double_sided,
            unlit: material.unlit,
            uv_transform: [
                [
                    material.uv_transform.matrix2.x_axis.x,
                    material.uv_transform.matrix2.x_axis.y,
                ],
                [
                    material.uv_transform.matrix2.y_axis.x,
                    material.uv_transform.matrix2.y_axis.y,
                ],
                [
                    material.uv_transform.translation.x,
                    material.uv_transform.translation.y,
                ],
            ],
            textures,
        };
        if descriptor.validate().is_err() {
            prepared.complete = false;
            continue;
        }
        let Ok(bytes) = serde_json::to_vec(&descriptor) else {
            continue;
        };
        let blob_id = BlobId(blake3::hash(&bytes).to_hex().to_string());
        if !prepared
            .materials
            .iter()
            .any(|candidate| candidate.blob_id == blob_id)
        {
            prepared.materials.push(PreparedRuntimeBlob {
                blob_id: blob_id.clone(),
                bytes,
            });
        }
        prepared.material_by_entity.insert(entity_path, blob_id.0);
        for texture in texture_payloads {
            if !prepared
                .textures
                .iter()
                .any(|candidate| candidate.blob_id == texture.blob_id)
            {
                prepared.textures.push(texture);
            }
        }
    }

    // A material is usable only when every texture it references was prepared
    // in this batch. This keeps a future Ready descriptor honest and lets the
    // source route handle missing or unsupported images.
    let texture_ids = prepared
        .textures
        .iter()
        .map(|payload| payload.blob_id.0.as_str())
        .collect::<HashSet<_>>();
    let material_ids = prepared
        .materials
        .iter()
        .filter_map(|payload| {
            let descriptor = serde_json::from_slice::<RuntimeMaterialBlob>(&payload.bytes).ok()?;
            let references = [
                descriptor.textures.base_color.as_deref(),
                descriptor.textures.normal.as_deref(),
                descriptor.textures.metallic_roughness.as_deref(),
                descriptor.textures.emissive.as_deref(),
                descriptor.textures.occlusion.as_deref(),
            ];
            references
                .iter()
                .flatten()
                .all(|blob_id| texture_ids.contains(blob_id))
                .then_some(payload.blob_id.0.clone())
        })
        .collect::<HashSet<_>>();
    prepared
        .material_by_entity
        .retain(|_, blob_id| material_ids.contains(blob_id));
    prepared
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/runtime/material_payload_tests.rs"]
mod material_payload_tests;
