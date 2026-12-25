//! Persistent per-layer qualified binary mirrors for canonical `.usda` layers.
//!
//! Stores digest-addressed [`LayerMirrorRecord`] entries under
//! `.usdhub/cache/layer-mirrors/` referencing immutable crate payloads in the
//! shared CAS pool (`objects/shared/`). Retained Scene revisions root active
//! mirror blobs so conservative GC preserves needed payloads while readers
//! pin candidate blobs only during verification and owned buffer materialization.

use std::path::{Path, PathBuf};

use anyhow::Result;
use usd_model::HashDigest;

use super::blobs::FilesystemBlobStore;
use crate::project::storage::ProjectStorageLayout;

mod gc;
mod lookup;
pub(crate) mod policy;
mod records;
mod warm;

pub(crate) use gc::{
    MAX_EXTRA_LAYER_MIRROR_BYTES, collect_layer_mirror_gc_plan, sweep_orphaned_mirror_temps,
};
pub(crate) use policy::{
    BinaryBackingQualification, WorktreeState, active_binary_backing_qualification,
};

use records::LayerMirrorRecord;

const LAYER_MIRROR_RECORD_SCHEMA_VERSION: u16 = 1;
const MAX_LAYER_MIRROR_SOURCE_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_LAYER_MIRROR_ARTIFACT_BYTES: usize =
    usd_bevy::live::DEFAULT_MAX_BINARY_LAYER_BYTES;
const MAX_SCENE_LAYER_MIRRORS: usize = 256;
const MAX_SCENE_LAYER_MIRROR_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LAYER_MIRROR_RECORD_BYTES: u64 = 128 * 1024;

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
mod tests;
