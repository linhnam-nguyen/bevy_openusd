//! Persistent per-layer qualified binary mirrors for canonical `.usda` layers.
//!
//! Stores digest-addressed [`LayerMirrorRecord`] entries under
//! `.usdhub/cache/layer-mirrors/` referencing immutable crate payloads in the
//! shared CAS pool (`objects/shared/`). Each Scene may publish a generation-
//! bound [`SceneBinaryMirrorsRecord`] manifest under
//! `.usdhub/cache/scenes/<scene_id>/binary-mirrors.json` so conservative GC
//! tracks active mirror blobs and readers can acquire live pin leases before
//! admitting cached binary layers.

use std::path::{Path, PathBuf};

use anyhow::Result;
use usd_model::HashDigest;

use super::blobs::FilesystemBlobStore;
use crate::project::storage::ProjectStorageLayout;

mod gc;
mod lookup;
mod policy;
mod records;
mod warm;

pub(crate) use gc::{
    collect_layer_mirror_gc_plan, collect_scene_binary_mirror_blobs, sweep_orphaned_mirror_temps,
};
pub(crate) use policy::{
    BinaryBackingQualification, WorktreeState, active_binary_backing_qualification,
};

use records::{LayerMirrorRecord, SceneBinaryMirrorsRecord, SceneBinaryMirrorsState};

const LAYER_MIRROR_RECORD_SCHEMA_VERSION: u16 = 1;
const SCENE_BINARY_MIRRORS_SCHEMA_VERSION: u16 = 1;
const MAX_LAYER_MIRROR_SOURCE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_LAYER_MIRROR_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;
const MAX_SCENE_LAYER_MIRRORS: usize = 256;
const MAX_SCENE_LAYER_MIRROR_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LAYER_MIRROR_RECORD_BYTES: u64 = 128 * 1024;
const MAX_SCENE_BINARY_MIRRORS_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LayerMirrorBudget {
    max_source_bytes: usize,
    max_artifact_bytes: usize,
    max_layers: usize,
    max_total_artifact_bytes: u64,
}

const DEFAULT_LAYER_MIRROR_BUDGET: LayerMirrorBudget = LayerMirrorBudget {
    max_source_bytes: MAX_LAYER_MIRROR_SOURCE_BYTES,
    max_artifact_bytes: MAX_LAYER_MIRROR_ARTIFACT_BYTES,
    max_layers: MAX_SCENE_LAYER_MIRRORS,
    max_total_artifact_bytes: MAX_SCENE_LAYER_MIRROR_TOTAL_BYTES,
};

trait WarmLayerObserver {
    fn after_step_a(&self, _project_root: &Path, _relative_path: &str) {}
    fn after_layer_reserved(&self, _project_root: &Path, _relative_path: &str) {}
}

struct NoopWarmObserver;

impl WarmLayerObserver for NoopWarmObserver {}

trait LookupPhaseObserver {
    fn after_phase_one(&self, project_root: &Path);
}

struct NoopLookupObserver;

impl LookupPhaseObserver for NoopLookupObserver {
    #[inline(always)]
    fn after_phase_one(&self, _project_root: &Path) {}
}

/// Store managing persistent per-layer qualified binary mirrors inside
/// `.usdhub/cache/`.
#[derive(Clone, Debug)]
pub(crate) struct LayerMirrorStore {
    layout: ProjectStorageLayout,
    qualification: BinaryBackingQualification,
}

impl LayerMirrorStore {
    pub(crate) fn new(project_root: &Path) -> Self {
        Self::with_qualification(project_root, active_binary_backing_qualification())
    }

    pub(crate) fn with_qualification(
        project_root: &Path,
        qualification: BinaryBackingQualification,
    ) -> Self {
        Self {
            layout: ProjectStorageLayout::new(project_root),
            qualification,
        }
    }

    fn mirror_record_path(&self, mirror_key: HashDigest) -> PathBuf {
        self.layout
            .cache_layer_mirrors_dir()
            .join(format!("{}.json", mirror_key.to_hex()))
    }

    fn layout(&self) -> &ProjectStorageLayout {
        &self.layout
    }

    fn shared_object_store(&self) -> Result<FilesystemBlobStore> {
        FilesystemBlobStore::new(self.layout.shared_cache_objects_dir())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/cache/layer_mirror_tests.rs"]
pub(crate) mod tests;
