//! Bounded background acquisition of read-only historical baseline geometry
//! and BIM metadata for viewport comparison review.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use bevy::asset::Assets;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology, VertexAttributeValues};
use bevy::prelude::*;
use openusd::sdf::Path as SdfPath;
use openusd::usd::{PrimPredicate, PrimStatus, Stage};
use openusd::vt::Value;
use usd_git::{GitRepository, Repository, RevisionId};
use usd_project::ProjectRoot;
use usd_semantic::{SemanticConfig, SemanticExtractor};
use viewport_protocol::HistoricalBimProperty;

use super::ComparisonPresentationState;
use super::filter::{BeforeGhostRequest, format_canonical_value, truncate_utf8};
use crate::cache::blobs::{FilesystemBlobStore, OBJECTS_DIRECTORY, get_mesh};
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::{SEMANTIC_CACHE_RELATIVE_PATH, SemanticStore, TursoSemanticStore};
use crate::viewport::stage::StageInfo;

const MAX_HISTORICAL_PROPERTIES: usize = 256;
const MAX_PROPERTY_NAME_BYTES: usize = 512;
const MAX_PROPERTY_VALUE_BYTES: usize = 4096;
const MAX_PROPERTY_META_BYTES: usize = 256;

/// Background acquisition job for one generation-fenced comparison plan.
pub(super) struct ComparisonAcquisitionRequest {
    pub(super) comparison_generation: u64,
    pub(super) stage_generation: u64,
    pub(super) project_root: PathBuf,
    pub(super) stage_relative_path: Option<PathBuf>,
    pub(super) baseline_revision_id: String,
    pub(super) requests: Vec<BeforeGhostRequest>,
    pub(super) cancelled: Arc<AtomicBool>,
}

/// One acquired historical mesh with its content digest and world transform.
pub(super) struct AcquiredGhostMesh {
    pub(super) prim_path: String,
    pub(super) mesh_digest: [u8; 32],
    pub(super) estimated_bytes: usize,
    pub(super) mesh: Mesh,
    pub(super) world_transform: Mat4,
}

/// Acquired geometry and read-only BIM metadata for one historical occurrence.
pub(super) struct AcquiredBeforeOccurrence {
    pub(super) occurrence_key: String,
    pub(super) meshes: Vec<AcquiredGhostMesh>,
    pub(super) properties: Vec<HistoricalBimProperty>,
    pub(super) unavailable_reason: Option<String>,
}

/// Complete generation-tagged result emitted by the background worker.
pub(super) struct ComparisonAcquisitionResult {
    pub(super) comparison_generation: u64,
    pub(super) stage_generation: u64,
    pub(super) occurrences: Vec<AcquiredBeforeOccurrence>,
    pub(super) global_unavailable_reason: Option<String>,
}

/// Single bounded background worker thread for historical geometry acquisition.
#[derive(Resource)]
pub(crate) struct ComparisonAcquisitionRuntime {
    tx: Option<mpsc::Sender<ComparisonAcquisitionRequest>>,
    rx: Mutex<mpsc::Receiver<ComparisonAcquisitionResult>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Default for ComparisonAcquisitionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ComparisonAcquisitionRuntime {
    pub(crate) fn new() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<ComparisonAcquisitionRequest>();
        let (res_tx, res_rx) = mpsc::channel::<ComparisonAcquisitionResult>();
        let handle = thread::Builder::new()
            .name("usdhub-comparison-acquire".to_owned())
            .spawn(move || run_worker(req_rx, res_tx))
            .map_err(|error| {
                bevy::log::warn!(
                    target: "comparison::presentation",
                    error = %error,
                    "failed to spawn historical geometry acquisition worker"
                );
            })
            .ok();

        Self {
            tx: handle.is_some().then_some(req_tx),
            rx: Mutex::new(res_rx),
            handle,
        }
    }

    pub(super) fn submit(&self, request: ComparisonAcquisitionRequest) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|sender| sender.send(request).is_ok())
    }

    pub(super) fn drain_results(&self) -> Vec<ComparisonAcquisitionResult> {
        let Ok(receiver) = self.rx.lock() else {
            return Vec::new();
        };
        let mut results = Vec::new();
        while let Ok(result) = receiver.try_recv() {
            results.push(result);
        }
        results
    }
}

impl Drop for ComparisonAcquisitionRuntime {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker(
    rx: mpsc::Receiver<ComparisonAcquisitionRequest>,
    tx: mpsc::Sender<ComparisonAcquisitionResult>,
) {
    while let Ok(request) = rx.recv() {
        if request.cancelled.load(Ordering::Acquire) {
            continue;
        }
        let result = acquire_before_occurrences(request);
        if tx.send(result).is_err() {
            break;
        }
    }
}

/// Drains completed background historical geometry acquisitions, discarding
/// stale generations and committing active leases and availability updates.
pub(super) fn drain_comparison_acquisition_results(
    runtime: Res<ComparisonAcquisitionRuntime>,
    stage_info: Res<StageInfo>,
    mut state: ResMut<ComparisonPresentationState>,
    mut meshes: ResMut<Assets<Mesh>>,
) {
    for result in runtime.drain_results() {
        let _ = process_acquisition_result(
            &mut state,
            stage_info.activation_generation,
            result,
            &mut meshes,
        );
    }
}

/// Applies one completed background acquisition result when both comparison
/// and stage activation generations still match; discards stale results.
pub(super) fn process_acquisition_result(
    state: &mut ComparisonPresentationState,
    stage_generation: u64,
    result: ComparisonAcquisitionResult,
    meshes: &mut Assets<Mesh>,
) -> bool {
    if result.comparison_generation != state.generation
        || result.stage_generation != stage_generation
    {
        return false;
    }
    apply_acquisition_result(state, result, meshes);
    true
}

fn apply_acquisition_result(
    state: &mut ComparisonPresentationState,
    result: ComparisonAcquisitionResult,
    meshes: &mut Assets<Mesh>,
) {
    state.active_cancel_token = None;

    if let Some(global_reason) = result.global_unavailable_reason {
        if let Some(plan) = &state.active_plan {
            for ghost in &plan.before_ghosts {
                if !state.acquired_ghosts.contains_key(&ghost.occurrence_key)
                    && !state
                        .unavailable_occurrences
                        .contains_key(&ghost.occurrence_key)
                {
                    state
                        .unavailable_occurrences
                        .insert(ghost.occurrence_key.clone(), global_reason.clone());
                }
            }
        }
    } else {
        for occurrence in result.occurrences {
            if !occurrence.properties.is_empty() {
                state
                    .historical_properties
                    .insert(occurrence.occurrence_key.clone(), occurrence.properties);
            }
            if let Some(reason) = occurrence.unavailable_reason {
                state
                    .unavailable_occurrences
                    .insert(occurrence.occurrence_key, reason);
                continue;
            }
            let mut resident_parts = Vec::with_capacity(occurrence.meshes.len());
            let mut budget_exceeded = false;
            for acquired in occurrence.meshes {
                if let Some(handle) = state.leases.acquire_mesh(
                    acquired.mesh_digest,
                    acquired.estimated_bytes,
                    acquired.mesh,
                    meshes,
                ) {
                    resident_parts.push(super::ResidentGhostMesh {
                        prim_path: acquired.prim_path,
                        mesh_digest: acquired.mesh_digest,
                        mesh_handle: handle,
                        world_transform: acquired.world_transform,
                    });
                } else {
                    budget_exceeded = true;
                    break;
                }
            }
            if budget_exceeded || resident_parts.is_empty() {
                let reason = if budget_exceeded {
                    "Historical geometry residency budget reached; some ghosts were omitted."
                        .to_owned()
                } else {
                    "Historical geometry for this occurrence is unavailable in the baseline revision."
                        .to_owned()
                };
                state
                    .unavailable_occurrences
                    .insert(occurrence.occurrence_key, reason);
            } else {
                state
                    .unavailable_occurrences
                    .remove(&occurrence.occurrence_key);
                state.acquired_ghosts.insert(
                    occurrence.occurrence_key,
                    super::ResidentGhostOccurrence {
                        parts: resident_parts,
                    },
                );
            }
        }
    }

    let packed_route_active = state.last_packed_route_active;
    let solari_supported = state.last_solari_supported;
    state.recompute_availability(packed_route_active, solari_supported);
    state.refresh_historical_selection_after_acquisition();
    state.ghosts_dirty = true;
    state.dirty_read_model = true;

    bevy::log::debug!(
        target: "comparison::presentation",
        generation = state.generation,
        resolved = state.availability.resolved_before_occurrences,
        missing = state.availability.missing_before_occurrences,
        resident_meshes = state.leases.resident_mesh_count(),
        resident_bytes = state.leases.resident_bytes(),
        "completed historical comparison geometry acquisition"
    );
}

fn acquire_before_occurrences(
    request: ComparisonAcquisitionRequest,
) -> ComparisonAcquisitionResult {
    let comparison_generation = request.comparison_generation;
    let stage_generation = request.stage_generation;

    if request.requests.is_empty() {
        return ComparisonAcquisitionResult {
            comparison_generation,
            stage_generation,
            occurrences: Vec::new(),
            global_unavailable_reason: None,
        };
    }

    if request.baseline_revision_id == "empty" {
        let reason = "Baseline revision is empty; historical geometry is unavailable.".to_owned();
        let occurrences = request
            .requests
            .into_iter()
            .map(|item| AcquiredBeforeOccurrence {
                occurrence_key: item.occurrence_key,
                meshes: Vec::new(),
                properties: Vec::new(),
                unavailable_reason: Some(reason.clone()),
            })
            .collect();
        return ComparisonAcquisitionResult {
            comparison_generation,
            stage_generation,
            occurrences,
            global_unavailable_reason: None,
        };
    }

    let Some(commit_oid) = request.baseline_revision_id.strip_prefix("git:") else {
        return ComparisonAcquisitionResult {
            comparison_generation,
            stage_generation,
            occurrences: Vec::new(),
            global_unavailable_reason: Some(
                "Historical baseline revision is not a committed Git snapshot.".to_owned(),
            ),
        };
    };

    let cached_blobs = load_cached_commit_blobs(&request.project_root, commit_oid);
    let blob_store = FilesystemBlobStore::new(request.project_root.join(OBJECTS_DIRECTORY)).ok();

    let repository = match Repository::open(&request.project_root) {
        Ok(repository) => repository,
        Err(error) => {
            bevy::log::warn!(
                target: "comparison::presentation",
                error = %error,
                "failed to open project Git repository for historical geometry"
            );
            return ComparisonAcquisitionResult {
                comparison_generation,
                stage_generation,
                occurrences: Vec::new(),
                global_unavailable_reason: Some(
                    "Baseline Git repository is unavailable.".to_owned(),
                ),
            };
        }
    };

    let temp_dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(error) => {
            bevy::log::warn!(
                target: "comparison::presentation",
                error = %error,
                "failed to create private materialization directory"
            );
            return ComparisonAcquisitionResult {
                comparison_generation,
                stage_generation,
                occurrences: Vec::new(),
                global_unavailable_reason: Some(
                    "Unable to allocate isolated staging directory for baseline revision."
                        .to_owned(),
                ),
            };
        }
    };

    if request.cancelled.load(Ordering::Acquire) {
        return ComparisonAcquisitionResult {
            comparison_generation,
            stage_generation,
            occurrences: Vec::new(),
            global_unavailable_reason: None,
        };
    }

    if let Err(error) =
        repository.materialize_revision(&RevisionId::new(commit_oid.to_owned()), temp_dir.path())
    {
        bevy::log::warn!(
            target: "comparison::presentation",
            commit_oid,
            error = %error,
            "failed to materialize baseline Git commit"
        );
        return ComparisonAcquisitionResult {
            comparison_generation,
            stage_generation,
            occurrences: Vec::new(),
            global_unavailable_reason: Some(
                "Baseline revision could not be materialized from Git.".to_owned(),
            ),
        };
    }

    let Some(stage_path) =
        resolve_baseline_stage_path(temp_dir.path(), request.stage_relative_path.as_deref())
    else {
        return ComparisonAcquisitionResult {
            comparison_generation,
            stage_generation,
            occurrences: Vec::new(),
            global_unavailable_reason: Some(
                "Baseline revision USD stage file is unavailable.".to_owned(),
            ),
        };
    };

    let stage_path_str = stage_path.to_string_lossy().into_owned();
    let stage = match Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&stage_path_str)
    {
        Ok(stage) => stage,
        Err(error) => {
            bevy::log::warn!(
                target: "comparison::presentation",
                commit_oid,
                error = %error,
                "failed to open materialized baseline USD stage"
            );
            return ComparisonAcquisitionResult {
                comparison_generation,
                stage_generation,
                occurrences: Vec::new(),
                global_unavailable_reason: Some(
                    "Baseline revision USD stage could not be opened.".to_owned(),
                ),
            };
        }
    };

    let stage_root_mat = Mat4::from_quat(stage_up_axis(&stage));
    let extractor = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector());
    let mut occurrences = Vec::with_capacity(request.requests.len());

    for item in request.requests {
        if request.cancelled.load(Ordering::Acquire) {
            return ComparisonAcquisitionResult {
                comparison_generation,
                stage_generation,
                occurrences: Vec::new(),
                global_unavailable_reason: None,
            };
        }
        occurrences.push(acquire_single_occurrence(
            &stage,
            stage_root_mat,
            &extractor,
            blob_store.as_ref(),
            &cached_blobs,
            item,
        ));
    }

    ComparisonAcquisitionResult {
        comparison_generation,
        stage_generation,
        occurrences,
        global_unavailable_reason: None,
    }
}

fn acquire_single_occurrence(
    stage: &Stage,
    stage_root_mat: Mat4,
    extractor: &SemanticExtractor,
    blob_store: Option<&FilesystemBlobStore>,
    cached_blobs: &HashMap<String, usd_model::BlobId>,
    item: BeforeGhostRequest,
) -> AcquiredBeforeOccurrence {
    let Ok(root_path) = SdfPath::try_from(item.prim_path.as_str()) else {
        return AcquiredBeforeOccurrence {
            occurrence_key: item.occurrence_key,
            meshes: Vec::new(),
            properties: Vec::new(),
            unavailable_reason: Some("Historical prim path is invalid.".to_owned()),
        };
    };

    let valid_prim = stage
        .prim(root_path.clone())
        .ok()
        .and_then(|prim| prim.is_valid().ok())
        .unwrap_or(false);
    if !valid_prim {
        return AcquiredBeforeOccurrence {
            occurrence_key: item.occurrence_key,
            meshes: Vec::new(),
            properties: Vec::new(),
            unavailable_reason: Some(
                "Historical prim was not found in the baseline revision.".to_owned(),
            ),
        };
    }

    let properties = extract_historical_bim_properties(stage, &root_path, extractor);
    let mesh_paths = collect_descendant_mesh_paths(stage, &root_path);
    let mut acquired_meshes = Vec::new();

    for mesh_path in mesh_paths {
        let mesh_path_str = mesh_path.as_str().to_owned();
        let mesh = blob_store
            .and_then(|store| {
                cached_blobs
                    .get(&mesh_path_str)
                    .and_then(|blob_id| get_mesh(store, blob_id).ok().flatten())
            })
            .or_else(|| {
                let read = usd_bevy::read::geom::read_mesh(stage, &mesh_path)
                    .ok()
                    .flatten()?;
                if read.points.is_empty() || read.face_vertex_counts.is_empty() {
                    return None;
                }
                Some(usd_bevy::mesh::mesh_from_usd(&read))
            });
        let Some(mesh) = mesh else {
            continue;
        };
        let (mesh_digest, estimated_bytes) = compute_mesh_digest(&mesh);
        let world_transform = compute_baseline_world_matrix(stage, &mesh_path, stage_root_mat);
        acquired_meshes.push(AcquiredGhostMesh {
            prim_path: mesh_path_str,
            mesh_digest,
            estimated_bytes,
            mesh,
            world_transform,
        });
    }

    let unavailable_reason = acquired_meshes.is_empty().then(|| {
        "Historical geometry for this occurrence is unavailable in the baseline revision."
            .to_owned()
    });

    AcquiredBeforeOccurrence {
        occurrence_key: item.occurrence_key,
        meshes: acquired_meshes,
        properties,
        unavailable_reason,
    }
}

fn load_cached_commit_blobs(
    project_root: &Path,
    commit_oid: &str,
) -> HashMap<String, usd_model::BlobId> {
    let database_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    if !database_path.is_file() {
        return HashMap::new();
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return HashMap::new();
    };
    let snapshot = runtime.block_on(async {
        let store = TursoSemanticStore::open(&database_path).await.ok()?;
        store.get_commit_snapshot(commit_oid).await.ok().flatten()
    });
    let Some(snapshot) = snapshot else {
        return HashMap::new();
    };
    snapshot
        .entities
        .into_values()
        .filter_map(|entity| {
            let blob_id = entity.geometry?.render_blob?;
            Some((entity.prim_path, blob_id))
        })
        .collect()
}

fn resolve_baseline_stage_path(
    materialized_root: &Path,
    fallback_relative: Option<&Path>,
) -> Option<PathBuf> {
    if let Ok(manifest) = ManifestStore::read_validated(materialized_root) {
        let layout = ProjectStorageLayout::new(materialized_root);
        let candidate = match manifest.raw().root {
            ProjectRoot::Empty => None,
            ProjectRoot::Scene(scene_id) => manifest
                .scene(scene_id)
                .map(|scene| layout.readable_scene_path(manifest.raw(), scene)),
            ProjectRoot::Model(model_id) => manifest.model(model_id).map(|model| {
                let canonical = layout.canonical_model_wrapper_path(model);
                if canonical.is_file() || layout.canonical_manifest_present() {
                    canonical
                } else {
                    layout.legacy_model_wrapper_path(model.id)
                }
            }),
        };
        if let Some(path) = candidate.filter(|path| path.is_file()) {
            return Some(path);
        }
    }

    fallback_relative
        .map(|relative| materialized_root.join(relative))
        .filter(|path| path.is_file())
}

fn stage_up_axis(stage: &Stage) -> Quat {
    let is_z = matches!(
        stage.stage_metadata("upAxis").ok().flatten(),
        Some(Value::Token(token)) if token.as_str() == "Z"
    );
    if is_z {
        Quat::from_rotation_x(-core::f32::consts::FRAC_PI_2)
    } else {
        Quat::IDENTITY
    }
}

fn collect_descendant_mesh_paths(stage: &Stage, root_path: &SdfPath) -> Vec<SdfPath> {
    let root_str = root_path.as_str();
    let predicate = PrimPredicate::new(
        PrimStatus::ACTIVE.union(PrimStatus::DEFINED),
        PrimStatus::ABSTRACT,
    )
    .with_instance_proxies(true);

    let mut paths = Vec::new();
    let _ = stage.traverse(predicate, |path: &SdfPath| {
        let path_str = path.as_str();
        let is_self_or_descendant = path_str == root_str
            || (path_str.starts_with(root_str)
                && path_str.as_bytes().get(root_str.len()) == Some(&b'/'));
        if !is_self_or_descendant {
            return;
        }
        let is_mesh = stage
            .prim(path.clone())
            .ok()
            .and_then(|prim| prim.type_name().ok().flatten())
            .is_some_and(|type_name| type_name.as_str() == "Mesh");
        if is_mesh {
            paths.push(path.clone());
        }
    });
    paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    paths
}

fn compute_baseline_world_matrix(stage: &Stage, prim_path: &SdfPath, stage_root_mat: Mat4) -> Mat4 {
    let mut ancestors = Vec::new();
    let mut cursor = prim_path.as_str();
    while cursor != "/" && !cursor.is_empty() {
        ancestors.push(cursor.to_owned());
        match cursor.rfind('/') {
            Some(0) | None => break,
            Some(index) => cursor = &cursor[..index],
        }
    }
    ancestors.reverse();

    let mut world = stage_root_mat;
    for ancestor in ancestors {
        let Ok(path) = SdfPath::try_from(ancestor.as_str()) else {
            continue;
        };
        if let Ok(Some(eval)) = usd_bevy::read::xform::read_local_xform_at(stage, &path, None) {
            if eval.resets_xform_stack {
                world = stage_root_mat * eval.matrix;
            } else {
                world *= eval.matrix;
            }
        }
    }
    world
}

fn extract_historical_bim_properties(
    stage: &Stage,
    prim_path: &SdfPath,
    extractor: &SemanticExtractor,
) -> Vec<HistoricalBimProperty> {
    let mut by_name: BTreeMap<String, HistoricalBimProperty> = BTreeMap::new();
    if let Ok(entity) = extractor.extract_entity(stage, prim_path) {
        for property in entity.properties {
            let name = property.name.trim();
            if name.is_empty() || name.contains('\0') {
                continue;
            }
            let unit = property.measurement.as_ref().map(|measurement| {
                truncate_utf8(
                    measurement
                        .source_unit
                        .as_ref()
                        .unwrap_or(&measurement.canonical_unit)
                        .as_str(),
                    MAX_PROPERTY_META_BYTES,
                )
            });
            let group = property_group_from_name(name)
                .map(|prefix| truncate_utf8(&prefix, MAX_PROPERTY_META_BYTES));
            by_name.insert(
                name.to_owned(),
                HistoricalBimProperty {
                    name: truncate_utf8(name, MAX_PROPERTY_NAME_BYTES),
                    value: truncate_utf8(
                        &format_canonical_value(&property.value),
                        MAX_PROPERTY_VALUE_BYTES,
                    ),
                    group,
                    unit,
                },
            );
        }
    }
    by_name
        .into_values()
        .take(MAX_HISTORICAL_PROPERTIES)
        .collect()
}

fn property_group_from_name(name: &str) -> Option<String> {
    name.split_once(':')
        .map(|(prefix, _)| prefix.trim())
        .filter(|prefix| !prefix.is_empty() && !prefix.contains('\0'))
        .map(str::to_owned)
}

fn compute_mesh_digest(mesh: &Mesh) -> ([u8; 32], usize) {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nemeton.comparison-ghost-mesh.v1\0");
    let topology_tag: u8 = match mesh.primitive_topology() {
        PrimitiveTopology::TriangleList => 1,
        PrimitiveTopology::TriangleStrip => 2,
        PrimitiveTopology::LineList => 3,
        PrimitiveTopology::LineStrip => 4,
        PrimitiveTopology::PointList => 5,
    };
    hasher.update(&[topology_tag]);

    let mut estimated_bytes = 0usize;
    if let Some(VertexAttributeValues::Float32x3(positions)) =
        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
    {
        hasher.update(b"pos");
        hasher.update(&(positions.len() as u64).to_le_bytes());
        for vertex in positions {
            for component in vertex {
                hasher.update(&component.to_bits().to_le_bytes());
            }
        }
        estimated_bytes = estimated_bytes.saturating_add(positions.len().saturating_mul(12));
    }
    if let Some(VertexAttributeValues::Float32x3(normals)) = mesh.attribute(Mesh::ATTRIBUTE_NORMAL)
    {
        hasher.update(b"nrm");
        hasher.update(&(normals.len() as u64).to_le_bytes());
        for normal in normals {
            for component in normal {
                hasher.update(&component.to_bits().to_le_bytes());
            }
        }
        estimated_bytes = estimated_bytes.saturating_add(normals.len().saturating_mul(12));
    }
    if let Some(VertexAttributeValues::Float32x2(uvs)) = mesh.attribute(Mesh::ATTRIBUTE_UV_0) {
        hasher.update(b"uv0");
        hasher.update(&(uvs.len() as u64).to_le_bytes());
        for uv in uvs {
            for component in uv {
                hasher.update(&component.to_bits().to_le_bytes());
            }
        }
        estimated_bytes = estimated_bytes.saturating_add(uvs.len().saturating_mul(8));
    }
    match mesh.indices() {
        Some(Indices::U16(indices)) => {
            hasher.update(b"i16");
            hasher.update(&(indices.len() as u64).to_le_bytes());
            for index in indices {
                hasher.update(&index.to_le_bytes());
            }
            estimated_bytes = estimated_bytes.saturating_add(indices.len().saturating_mul(2));
        }
        Some(Indices::U32(indices)) => {
            hasher.update(b"i32");
            hasher.update(&(indices.len() as u64).to_le_bytes());
            for index in indices {
                hasher.update(&index.to_le_bytes());
            }
            estimated_bytes = estimated_bytes.saturating_add(indices.len().saturating_mul(4));
        }
        None => {
            hasher.update(b"idx0");
        }
    }

    (*hasher.finalize().as_bytes(), estimated_bytes.max(64))
}
