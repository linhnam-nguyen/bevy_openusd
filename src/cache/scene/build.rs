//! Scene-owned cache index construction and payload extraction.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use bevy::app::App;
use bevy::asset::Assets;
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use openusd::sdf;
use openusd::usd::Stage;
use usd_model::HashDigest;
use usd_project::{SceneId, SceneMemberTarget};

use super::super::SceneCacheStore;
use super::super::blobs::{BlobStore, FilesystemBlobStore, prepare_mesh_payload};
use super::super::contract::{
    CachedHierarchyMetadata, CachedTransform, HierarchyChildCount,
    SCENE_CACHE_INDEX_SCHEMA_VERSION, SCENE_SPATIAL_INDEX_SCHEMA_VERSION, SceneCacheBlobRef,
    SceneCacheEntry, SceneCacheEntryKind, SceneCacheIndex, SceneSpatialEntry, SceneSpatialIndex,
};
use super::payload::prepare_animation_payload;
use crate::document::runtime::payload::{
    PreparedRuntimePayloads, prepare_runtime_payloads_for_paths,
};

pub(crate) struct OwnedPrimExtraction {
    pub(crate) path: String,
    pub(crate) transform: usd_model::TransformSignature,
    pub(crate) bounds: Option<usd_model::Bounds3>,
    pub(crate) bim_enabled: bool,
    pub(crate) semantic_key: Option<String>,
    pub(crate) hierarchy: CachedHierarchyMetadata,
    pub(crate) mesh: Option<Mesh>,
}

#[derive(Default)]
pub(super) struct ScenePayloadRefs {
    pub(super) material_by_path: HashMap<String, SceneCacheBlobRef>,
    pub(super) animation_by_path: HashMap<String, SceneCacheBlobRef>,
}

pub(super) fn extract_owned_prim_hierarchy(
    stage: &Stage,
    prim_path: &str,
) -> Result<CachedHierarchyMetadata> {
    let authored = usd_bevy::route::geom::read_authored_hierarchy_metadata(stage, prim_path)?;
    Ok(CachedHierarchyMetadata {
        metadata_populated: true,
        display_name: authored.display_name,
        type_name: authored.type_name,
        child_count: if authored.unloaded_payload {
            HierarchyChildCount::Unknown
        } else {
            HierarchyChildCount::Known(0)
        },
        authored_visible: authored.authored_visible,
        transparent: authored.transparent,
        movable_import_root:
            crate::project::scene::members::placement::is_eligible_movable_import_root(
                stage, prim_path,
            ),
        target_kind: authored.target.as_ref().map(|target| target.kind.clone()),
        target_id: authored.target.as_ref().map(|target| target.id.clone()),
        composed_descendants: None,
    })
}

pub(super) fn extract_owned_prim_metadata(
    stage: &Stage,
    prim_path: &str,
    config: &usd_semantic::SemanticConfig,
) -> Result<(bool, Option<String>)> {
    let sdf_path = sdf::path(prim_path)?;
    let (semantic, _) = usd_semantic::extract_metadata(stage, &sdf_path, config)?;
    let semantic_key = usd_semantic::resolve_identity(stage, &sdf_path, &config.identity)
        .ok()
        .map(|(key, _)| key.as_str().to_owned());
    Ok((semantic.is_bim_entity(), semantic_key))
}

pub(super) fn extract_owned_prim_transform(
    stage: &Stage,
    prim_path: &str,
    config: &usd_semantic::SemanticConfig,
) -> Result<usd_model::TransformSignature> {
    let sdf_path = sdf::path(prim_path)?;
    usd_semantic::extract_transform(stage, &sdf_path, config)
}

pub(super) fn extract_owned_prim_geometry(
    stage: &Stage,
    prim_path: &str,
    config: &usd_semantic::SemanticConfig,
) -> Result<(Option<usd_model::Bounds3>, Option<Mesh>)> {
    let sdf_path = sdf::path(prim_path)?;
    let geometry = usd_semantic::extract_geometry(stage, &sdf_path, config)?;
    let mesh = if geometry.is_some() {
        usd_bevy::read::geom::read_mesh(stage, &sdf_path)?
            .map(|read| usd_bevy::mesh::mesh_from_usd(&read))
    } else {
        None
    };
    Ok((geometry.map(|geometry| geometry.local_bounds), mesh))
}

pub(super) fn extract_owned_prim_full(
    stage: &Stage,
    prim_path: &str,
    config: &usd_semantic::SemanticConfig,
) -> Result<OwnedPrimExtraction> {
    let transform = extract_owned_prim_transform(stage, prim_path, config)?;
    let (bounds, mesh) = extract_owned_prim_geometry(stage, prim_path, config)?;
    let (bim_enabled, semantic_key) = extract_owned_prim_metadata(stage, prim_path, config)?;
    let hierarchy = extract_owned_prim_hierarchy(stage, prim_path)?;
    Ok(OwnedPrimExtraction {
        path: prim_path.to_owned(),
        transform,
        bounds,
        bim_enabled,
        semantic_key,
        hierarchy,
        mesh,
    })
}

pub(super) fn eligible_lod_paths(
    stage: &Stage,
    payload_paths: &[String],
) -> Option<HashSet<String>> {
    super::super::derived_lod::enabled().then(|| {
        payload_paths
            .iter()
            .filter_map(|path| {
                let prim = stage.prim(path.as_str()).ok()?;
                super::super::derived_lod::source_eligible(&prim)
                    .ok()?
                    .then_some(path.clone())
            })
            .collect::<HashSet<_>>()
    })
}

pub(crate) fn build_scene_cache_index(
    project_root: &Path,
    scene_id: SceneId,
    generation: u64,
) -> Result<(SceneCacheIndex, SceneSpatialIndex)> {
    let path = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let live =
        usd_bevy::LiveStage::open_document(&path).context("capture Scene-owned cache source")?;
    build_scene_cache_index_from_snapshot(project_root, scene_id, generation, &live)
}

pub(crate) fn build_scene_cache_index_from_snapshot(
    project_root: &Path,
    scene_id: SceneId,
    generation: u64,
    live: &usd_bevy::LiveStage,
) -> Result<(SceneCacheIndex, SceneSpatialIndex)> {
    let stage = &live.stage;
    let members = crate::project::scene::authoring::read_scene_members_from_stage(stage, scene_id)?;
    let member_roots = members
        .iter()
        .map(|member| crate::project::scene::authoring::scene_member_path(member.id))
        .collect::<HashSet<_>>();
    let mut owned_paths = Vec::new();
    collect_owned_prim_paths(stage, "/SceneRoot", &member_roots, &mut owned_paths)?;

    let config = usd_semantic::SemanticConfig::default();
    let mut extracted = Vec::with_capacity(owned_paths.len());
    for prim_path in &owned_paths {
        extracted.push(extract_owned_prim_full(stage, prim_path, &config)?);
    }

    let payload_paths = extracted
        .iter()
        .filter(|owned| owned.mesh.is_some())
        .map(|owned| owned.path.clone())
        .collect::<Vec<_>>();
    let eligible_lods = eligible_lod_paths(stage, &payload_paths);
    let prepared = prepare_scene_payloads(live, &payload_paths)?;
    // A late texture read that cannot be resolved from the frozen input map
    // makes the snapshot ineligible for persistent Ready, not a new disk read.
    live.opened_resolver_bindings()?
        .context("Scene extraction has no sealed resolver bindings")?;
    let store = SceneCacheStore::new(project_root);
    let object_store = store.object_store(scene_id)?;
    let geometry_refs = persist_owned_meshes_parallel(&object_store, &mut extracted)?;
    let payload_refs = persist_scene_payloads(&object_store, &prepared)?;

    let mut entries = member_entries(scene_id, stage, members);
    for owned in extracted {
        let geometry = geometry_refs.get(&owned.path).cloned();
        let content_hash = geometry
            .as_ref()
            .map(|blob| HashDigest::from_hex(&blob.blob_id.0))
            .transpose()
            .context("decode Scene-owned geometry content hash")?;
        entries.push(SceneCacheEntry {
            address: super::super::contract::SceneCacheAddress {
                scene_id,
                occurrence: super::super::contract::SceneCacheOccurrence::PrimPath(
                    owned.path.clone(),
                ),
            },
            parent: None,
            transform: CachedTransform::Prim(owned.transform),
            bounds: owned.bounds,
            cacheable: geometry.is_some(),
            bim_enabled: owned.bim_enabled,
            geometry,
            material: payload_refs.material_by_path.get(&owned.path).cloned(),
            animation: payload_refs.animation_by_path.get(&owned.path).cloned(),
            semantic_key: owned.semantic_key,
            kind: SceneCacheEntryKind::OwnedPrim {
                prim_path: owned.path,
            },
            content_hash,
            hierarchy: owned.hierarchy,
        });
    }
    entries.sort_by(|left, right| left.address.cmp(&right.address));
    assign_parent_indexes(&mut entries)?;

    let index = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation,
        entries,
    };
    index.validate(scene_id, generation)?;
    if let Some(eligible) = eligible_lods
        && let Err(error) = super::super::derived_lod::prepare_scene_lods(
            project_root,
            scene_id,
            generation,
            &eligible,
            &object_store,
            &index.entries,
        )
    {
        log::warn!("generated LOD preparation kept source geometry: {error:#}");
    }
    let spatial = build_spatial_index(&index);
    spatial.validate(scene_id, generation)?;
    Ok((index, spatial))
}

pub(super) fn prepare_scene_materials(
    live: &usd_bevy::LiveStage,
    owned_paths: &[String],
) -> Result<PreparedRuntimePayloads> {
    if owned_paths.is_empty() {
        return Ok(PreparedRuntimePayloads::default());
    }
    let mut app = App::new();
    app.add_plugins(usd_bevy::UsdPlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>();
    // project_paths installs the sealed SnapshotTextures source. Never discover
    // or reopen live archives while producing revision-labelled payloads.
    let mut entities = usd_bevy::PrimEntities::default();
    let requested = owned_paths.iter().map(String::as_str).collect::<Vec<_>>();
    usd_bevy::project_paths(app.world_mut(), live, &mut entities, &requested)
        .context("project Scene-owned material payloads")?;
    Ok(prepare_runtime_payloads_for_paths(
        app.world_mut(),
        owned_paths,
    ))
}

pub(super) fn prepare_scene_animations(
    stage: &Stage,
    owned_paths: &[String],
) -> Result<HashMap<String, Vec<u8>>> {
    owned_paths
        .iter()
        .filter_map(|path| {
            prepare_animation_payload(stage, path)
                .transpose()
                .map(|result| result.map(|bytes| (path.clone(), bytes)))
        })
        .collect::<Result<HashMap<_, _>>>()
}

fn prepare_scene_payloads(
    live: &usd_bevy::LiveStage,
    owned_paths: &[String],
) -> Result<(PreparedRuntimePayloads, HashMap<String, Vec<u8>>)> {
    let materials = prepare_scene_materials(live, owned_paths)?;
    let animations = prepare_scene_animations(&live.stage, owned_paths)?;
    Ok((materials, animations))
}

pub(super) fn persist_material_payloads(
    store: &FilesystemBlobStore,
    materials: &PreparedRuntimePayloads,
) -> Result<HashMap<String, SceneCacheBlobRef>> {
    let material_ids = materials
        .materials
        .iter()
        .chain(materials.textures.iter())
        .map(|payload| (&payload.blob_id, &payload.bytes));
    for (blob_id, bytes) in material_ids {
        let stored = store.put(bytes)?;
        ensure!(stored == *blob_id, "Scene material/texture digest mismatch");
    }
    let mut material_by_path = HashMap::new();
    for (path, blob_id) in &materials.material_by_entity {
        let blob_id = usd_model::BlobId(blob_id.clone());
        let bytes = materials
            .materials
            .iter()
            .find(|payload| payload.blob_id == blob_id)
            .map(|payload| payload.bytes.len() as u64)
            .context("material payload missing from prepared Scene batch")?;
        material_by_path.insert(
            path.clone(),
            SceneCacheBlobRef {
                blob_id,
                byte_size: bytes,
            },
        );
    }
    Ok(material_by_path)
}

pub(super) fn persist_animation_payloads(
    store: &FilesystemBlobStore,
    animations: &HashMap<String, Vec<u8>>,
) -> Result<HashMap<String, SceneCacheBlobRef>> {
    let mut animation_by_path = HashMap::new();
    for (path, bytes) in animations {
        let blob_id = store.put(bytes)?;
        animation_by_path.insert(
            path.clone(),
            SceneCacheBlobRef {
                blob_id,
                byte_size: bytes.len() as u64,
            },
        );
    }
    Ok(animation_by_path)
}

fn persist_scene_payloads(
    store: &FilesystemBlobStore,
    (materials, animations): &(PreparedRuntimePayloads, HashMap<String, Vec<u8>>),
) -> Result<ScenePayloadRefs> {
    let material_by_path = persist_material_payloads(store, materials)?;
    let animation_by_path = persist_animation_payloads(store, animations)?;
    Ok(ScenePayloadRefs {
        material_by_path,
        animation_by_path,
    })
}

pub(super) fn collect_owned_prim_paths(
    stage: &Stage,
    parent_path: &str,
    member_roots: &HashSet<String>,
    out: &mut Vec<String>,
) -> Result<()> {
    let parent = stage.prim(sdf::path(parent_path)?)?;
    let mut children = parent.filtered_children(super::hierarchy::logical_traversal_predicate())?;
    children.sort_unstable_by(|left, right| left.path().as_str().cmp(right.path().as_str()));
    for child in children {
        let path = child.path().as_str().to_owned();
        if member_roots.contains(&path) {
            continue;
        }
        out.push(path.clone());
        collect_owned_prim_paths(stage, &path, member_roots, out)?;
    }
    Ok(())
}

pub(super) fn member_entries(
    scene_id: SceneId,
    stage: &Stage,
    members: Vec<usd_project::SceneMember>,
) -> Vec<SceneCacheEntry> {
    let composed_paths = if members.is_empty() {
        Ok(Vec::new())
    } else {
        super::hierarchy::composed_paths(stage)
    };
    if let Err(error) = &composed_paths {
        log::warn!("composed member hierarchy inventory unavailable: {error:#}");
    }
    members
        .into_iter()
        .map(|member| {
            let member_path = crate::project::scene::authoring::scene_member_path(member.id);
            let (kind, target_kind, target_id) = match member.target {
                SceneMemberTarget::Scene(child) => (
                    SceneCacheEntryKind::ChildScene {
                        scene_id: child,
                        member_id: member.id,
                    },
                    "scene".to_owned(),
                    child.to_string(),
                ),
                SceneMemberTarget::Model(model) => (
                    SceneCacheEntryKind::ChildModel {
                        model_id: model,
                        member_id: member.id,
                    },
                    "model".to_owned(),
                    model.to_string(),
                ),
            };
            let mut hierarchy = match extract_owned_prim_hierarchy(stage, &member_path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    log::warn!("unqualified member hierarchy {member_path}: {error:#}");
                    CachedHierarchyMetadata::default()
                }
            };
            let root_loaded = hierarchy.metadata_populated
                && hierarchy.child_count != HierarchyChildCount::Unknown;
            hierarchy.child_count = HierarchyChildCount::Unknown;
            if root_loaded && let Ok(paths) = composed_paths.as_ref() {
                match super::hierarchy::collect_composed_member_descendants(
                    stage,
                    paths,
                    &member_path,
                ) {
                    Ok(descendants) => {
                        let count = descendants
                            .iter()
                            .filter(|row| {
                                row.prim_path
                                    .rsplit_once('/')
                                    .is_some_and(|(parent, _)| parent == member_path)
                            })
                            .count();
                        if let Ok(count) = u32::try_from(count) {
                            hierarchy.child_count = HierarchyChildCount::Known(count);
                            hierarchy.composed_descendants = Some(descendants);
                        }
                    }
                    Err(error) => {
                        log::warn!("incomplete member hierarchy {member_path}: {error:#}")
                    }
                }
            }
            if hierarchy.target_kind.is_none() {
                hierarchy.target_kind = Some(target_kind);
            }
            if hierarchy.target_id.is_none() {
                hierarchy.target_id = Some(target_id);
            }
            SceneCacheEntry {
                address: super::super::contract::SceneCacheAddress {
                    scene_id,
                    occurrence: super::super::contract::SceneCacheOccurrence::Member(member.id),
                },
                parent: None,
                transform: CachedTransform::Placement(member.transform),
                bounds: None,
                cacheable: false,
                bim_enabled: false,
                geometry: None,
                material: None,
                animation: None,
                semantic_key: None,
                kind,
                content_hash: None,
                hierarchy,
            }
        })
        .collect()
}

pub(crate) fn assign_parent_indexes(entries: &mut [SceneCacheEntry]) -> Result<()> {
    let path_indexes = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match &entry.kind {
            SceneCacheEntryKind::OwnedPrim { prim_path } => Some((prim_path.clone(), index as u32)),
            SceneCacheEntryKind::ChildScene { member_id, .. }
            | SceneCacheEntryKind::ChildModel { member_id, .. } => Some((
                crate::project::scene::authoring::scene_member_path(*member_id),
                index as u32,
            )),
        })
        .collect::<HashMap<_, _>>();
    let mut direct_children = vec![0_u32; entries.len()];
    for entry in entries.iter_mut() {
        let prim_path = match &entry.kind {
            SceneCacheEntryKind::OwnedPrim { prim_path } => prim_path.clone(),
            SceneCacheEntryKind::ChildScene { member_id, .. }
            | SceneCacheEntryKind::ChildModel { member_id, .. } => {
                crate::project::scene::authoring::scene_member_path(*member_id)
            }
        };
        let parent_path = prim_path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .unwrap_or_default();
        entry.parent = path_indexes.get(parent_path).copied();
        if let Some(parent) = entry.parent {
            if let Some(count) = direct_children.get_mut(parent as usize) {
                *count = count.saturating_add(1);
            }
        }
    }
    for (index, entry) in entries.iter_mut().enumerate() {
        // Composed member descendants are stored as metadata, not geometry entries.
        if matches!(entry.kind, SceneCacheEntryKind::OwnedPrim { .. })
            && entry.hierarchy.child_count != HierarchyChildCount::Unknown
        {
            entry.hierarchy.child_count = HierarchyChildCount::Known(direct_children[index]);
        }
    }
    Ok(())
}

pub(crate) fn build_spatial_index(index: &SceneCacheIndex) -> SceneSpatialIndex {
    SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id: index.scene_id,
        generation: index.generation,
        entries: index
            .entries
            .iter()
            .filter_map(|entry| {
                entry.bounds.map(|bounds| SceneSpatialEntry {
                    address: entry.address.clone(),
                    bounds,
                })
            })
            .collect(),
    }
}

pub(crate) fn persist_owned_meshes_parallel(
    store: &FilesystemBlobStore,
    extracted: &mut [OwnedPrimExtraction],
) -> Result<HashMap<String, SceneCacheBlobRef>> {
    let meshes = extracted
        .iter_mut()
        .filter_map(|owned| owned.mesh.take().map(|mesh| (owned.path.clone(), mesh)))
        .collect::<Vec<_>>();
    if meshes.is_empty() {
        return Ok(HashMap::new());
    }
    let worker_count = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .min(4)
        .min(meshes.len());
    let chunk_size = meshes.len().div_ceil(worker_count);
    let chunks = std::thread::scope(|scope| -> Result<Vec<Vec<(String, SceneCacheBlobRef)>>> {
        let mut handles = Vec::new();
        for chunk in meshes.chunks(chunk_size) {
            let store = store.clone();
            handles.push(
                scope.spawn(move || -> Result<Vec<(String, SceneCacheBlobRef)>> {
                    let mut persisted = Vec::with_capacity(chunk.len());
                    for (path, mesh) in chunk {
                        let prepared = prepare_mesh_payload(mesh)?;
                        let stored = store.put(&prepared.bytes)?;
                        ensure!(stored == prepared.blob_id, "Scene geometry digest mismatch");
                        persisted.push((
                            path.clone(),
                            SceneCacheBlobRef {
                                blob_id: stored,
                                byte_size: prepared.bytes.len() as u64,
                            },
                        ));
                    }
                    Ok(persisted)
                }),
            );
        }
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("Scene cache worker panicked"))
                    .and_then(|result| result)
            })
            .collect()
    })?;
    Ok(chunks.into_iter().flatten().collect())
}
