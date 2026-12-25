//! Controlled baseline harness comparing layered `.usda` and `.usdc` sources.
//!
//! Consumes the shared deterministic fixture and typed qualification module so
//! every timed pair is proven equivalent across authored layers and both
//! composed load policies before profiling. Measures source capture, stage open,
//! proof fingerprinting, isolated layer decoding, prim traversal, semantic BIM
//! reads, mesh array reads, headless Bevy projection proxies, canonical
//! readiness proxy, `.usda` export, and `.usdc` regeneration. Unsupported or
//! failing measurements are recorded explicitly rather than coerced to zero.

#[path = "../../integration/usd/source_format_qualification.rs"]
mod source_format_qualification;

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, ensure};
use bevy::asset::{AssetApp, AssetPlugin, Assets};
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use bevy::prelude::{App, MinimalPlugins, Mut};
use openusd::ar::{AssetBuffer, SharedBuffer};
use openusd::gf::Vec3f;
use openusd::usd::{InitialLoadSet, Stage};
use openusd::usda;
use openusd::usdc::CrateData;
use serde::Serialize;
use tempfile::{NamedTempFile, TempDir};
use usd_bevy::live::PreparedDocumentSource;
use usd_bevy::mesh::mesh_from_usd;
use usd_bevy::read::geom::read_mesh;
use usd_bevy::{LiveStage, PrimEntities, ProjectionSeed, UsdPlugin, project_stage};
use usd_semantic::SemanticConfig;

use source_format_qualification::{
    FileDigest, FixtureKind, FixtureLayerMapping, LayerFormat, QualifiedFixturePair,
    QualifiedSemanticSummary, build_and_qualify_fixture, collect_directory_digests,
    collect_prim_paths, compare_stage_values, expected_mesh_paths, export_stage_to_format,
    open_stage, qualify_exported_directory, verify_directory_digests,
};

const REPORT_SCHEMA: &str = "usdhub.source_format_baseline.v4";
const OPENUSD_PIN_REV: &str = "29e87dd149aba54dd9f2bd400bf86e9504d46dfc";
const DEFAULT_REPS: usize = 3;
const REPS_ENV: &str = "USDHUB_SOURCE_BASELINE_REPS";
const OUT_ENV: &str = "USDHUB_SOURCE_BASELINE_OUT";
const REQUIRE_OUT_ENV: &str = "USDHUB_SOURCE_BASELINE_REQUIRE_OUT";
const CACHE_COPY_POLICY: &str = "fresh_directory_copy_per_rep_no_os_page_cache_drop";
const ISOLATION_MODE: &str = "in_process_mutex_serialized_allocator_recommended_single_test_thread";
const VARIANT_ORDER_POLICY: &str = "rotated_per_repetition_mod_3";
const HEAP_SCOPE_NOTE: &str = "process_global_allocator";
const GPU_NOTE: &str = "headless_no_gpu_device_queried";
const BOUNDED_OPEN_PEAK_HEAP_NOTE: &str = "comparable_in_process_peak_heap_delta_across_source_capture_and_stage_open_before_exports_and_qualification";
const OS_PEAK_WORKING_SET_NOTE: &str =
    "process_lifetime_hwm_not_reset_per_sample_in_process; excluded_from_memory_decision";

const UNAVAILABLE_CACHE_FIRST_ACTIVATION: &str = "usdview cache and viewport stage lifecycle modules are crate-private; inaccessible from external test binaries without broadening production visibility";
const UNAVAILABLE_DELIVERED_GPU_FRAME: &str = "headless test harness has no GPU swapchain or media encoder; headless_projection_unseeded_proxy is reported separately and not counted as a delivered frame";
const UNAVAILABLE_SEALED_LOAD_NONE: &str = "LiveStage::open_prepared_document uses InitialLoadSet::LoadAll; no safe public sealed-mmap LoadNone stage open exists without production API changes";
const UNAVAILABLE_LOAD_NONE_CAPTURE: &str =
    "PreparedDocumentSource::capture uses InitialLoadSet::LoadAll and is not run for LoadNone";
const UNAVAILABLE_LOAD_NONE_PROOF: &str =
    "OpenedSourceProof requires a sealed LoadAll LiveStage; unavailable for LoadNone";
const UNAVAILABLE_LOAD_NONE_EXPORT: &str =
    "full layer closure is not loaded under InitialLoadSet::LoadNone";

#[cfg(windows)]
const MEMORY_METHOD_NOTE: &str = "win32_k32_get_process_memory_info";
#[cfg(target_os = "linux")]
const MEMORY_METHOD_NOTE: &str = "proc_self_status_and_stat";
#[cfg(not(any(windows, target_os = "linux")))]
const MEMORY_METHOD_NOTE: &str = "process_memory_counters_unavailable_on_platform";

/// Tracks live and peak bytes across the process global allocator.
struct TrackingAllocator {
    current_bytes: AtomicU64,
    peak_bytes: AtomicU64,
}

impl TrackingAllocator {
    const fn new() -> Self {
        Self {
            current_bytes: AtomicU64::new(0),
            peak_bytes: AtomicU64::new(0),
        }
    }

    fn record_alloc(&self, size: usize) {
        let size = u64::try_from(size).unwrap_or(u64::MAX);
        let current = self
            .current_bytes
            .fetch_add(size, Ordering::Relaxed)
            .saturating_add(size);
        let mut peak = self.peak_bytes.load(Ordering::Relaxed);
        while current > peak {
            match self.peak_bytes.compare_exchange_weak(
                peak,
                current,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => peak = observed,
            }
        }
    }

    fn record_dealloc(&self, size: usize) {
        let size = u64::try_from(size).unwrap_or(u64::MAX);
        let _ = self
            .current_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.saturating_sub(size))
            });
    }

    fn reset_peak(&self) -> u64 {
        let current = self.current_bytes.load(Ordering::Relaxed);
        self.peak_bytes.store(current, Ordering::Relaxed);
        current
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.current_bytes.load(Ordering::Relaxed),
            self.peak_bytes.load(Ordering::Relaxed),
        )
    }
}

// SAFETY: Every allocation, deallocation, and reallocation delegates directly to
// `std::alloc::System` with unchanged layout and pointer invariants.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forwarded unchanged to the system allocator.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            self.record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.record_dealloc(layout.size());
        // SAFETY: Forwarded unchanged to the system allocator.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Forwarded unchanged to the system allocator.
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            if new_size >= layout.size() {
                self.record_alloc(new_size - layout.size());
            } else {
                self.record_dealloc(layout.size() - new_size);
            }
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator::new();

/// Process-wide serialization guard preventing concurrent test threads from
/// racing on global allocator peaks or report writes.
static MEASUREMENT_LOCK: Mutex<()> = Mutex::new(());

static RUN_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn next_run_id() -> String {
    let seq = RUN_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("pid{}-seq{seq}-ns{nanos}", std::process::id())
}

struct SharedReportState {
    run_id: String,
    expected_fixtures: Vec<String>,
    fixture_outcomes: BTreeMap<String, FixtureOutcome>,
    samples: Vec<SampleRecord>,
}

impl Default for SharedReportState {
    fn default() -> Self {
        Self {
            run_id: next_run_id(),
            expected_fixtures: Vec::new(),
            fixture_outcomes: BTreeMap::new(),
            samples: Vec::new(),
        }
    }
}

static REPORT_STATE: OnceLock<Mutex<SharedReportState>> = OnceLock::new();

/// OS-level process resident memory and page-fault counters.
#[derive(Clone, Copy, Debug)]
struct ProcessMemoryCounters {
    working_set_bytes: u64,
    peak_working_set_bytes: u64,
    page_faults: u64,
}

impl ProcessMemoryCounters {
    #[cfg(windows)]
    fn read() -> Option<Self> {
        let mut counters = win32::ProcessMemoryCounters::default();
        let size = u32::try_from(std::mem::size_of::<win32::ProcessMemoryCounters>()).ok()?;
        counters.cb = size;
        // SAFETY: `counters` is a live, writable `PROCESS_MEMORY_COUNTERS` with
        // `size` matching its exact byte layout, and `GetCurrentProcess` returns
        // the pseudo-handle for the calling process.
        let ok = unsafe {
            win32::K32GetProcessMemoryInfo(win32::GetCurrentProcess(), &raw mut counters, size)
        };
        (ok != 0).then_some(Self {
            working_set_bytes: u64::try_from(counters.working_set_size).unwrap_or(u64::MAX),
            peak_working_set_bytes: u64::try_from(counters.peak_working_set_size)
                .unwrap_or(u64::MAX),
            page_faults: u64::from(counters.page_fault_count),
        })
    }

    #[cfg(target_os = "linux")]
    fn read() -> Option<Self> {
        // After the parenthesized command name, `minflt` is field 8.
        let stat = fs::read_to_string("/proc/self/stat").ok()?;
        let page_faults = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(7)?
            .parse::<u64>()
            .ok()?;
        let status = fs::read_to_string("/proc/self/status").ok()?;
        let kib = |key: &str| -> Option<u64> {
            let line = status.lines().find(|line| line.starts_with(key))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        };
        Some(Self {
            working_set_bytes: kib("VmRSS:")?.saturating_mul(1024),
            peak_working_set_bytes: kib("VmHWM:")?.saturating_mul(1024),
            page_faults,
        })
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn read() -> Option<Self> {
        None
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    /// Mirror of `PROCESS_MEMORY_COUNTERS` from `psapi.h`.
    #[repr(C)]
    #[derive(Default)]
    pub struct ProcessMemoryCounters {
        pub cb: u32,
        pub page_fault_count: u32,
        pub peak_working_set_size: usize,
        pub working_set_size: usize,
        pub quota_peak_paged_pool_usage: usize,
        pub quota_paged_pool_usage: usize,
        pub quota_peak_non_paged_pool_usage: usize,
        pub quota_non_paged_pool_usage: usize,
        pub pagefile_usage: usize,
        pub peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            size: u32,
        ) -> i32;
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum SourceFormatVariant {
    UsdaOwned,
    UsdcOwned,
    UsdcSealedMmap,
}

impl SourceFormatVariant {
    const ALL: [Self; 3] = [Self::UsdaOwned, Self::UsdcOwned, Self::UsdcSealedMmap];

    fn as_str(self) -> &'static str {
        match self {
            Self::UsdaOwned => "usda_owned",
            Self::UsdcOwned => "usdc_owned",
            Self::UsdcSealedMmap => "usdc_sealed_mmap",
        }
    }

    fn format(self) -> LayerFormat {
        match self {
            Self::UsdaOwned => LayerFormat::Usda,
            Self::UsdcOwned | Self::UsdcSealedMmap => LayerFormat::Usdc,
        }
    }

    fn rotated(repetition: usize) -> [Self; 3] {
        let offset = repetition % Self::ALL.len();
        [
            Self::ALL[offset],
            Self::ALL[(offset + 1) % Self::ALL.len()],
            Self::ALL[(offset + 2) % Self::ALL.len()],
        ]
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum LoadPolicyMode {
    LoadAll,
    LoadNone,
}

impl LoadPolicyMode {
    const ALL: [Self; 2] = [Self::LoadAll, Self::LoadNone];

    fn as_str(self) -> &'static str {
        match self {
            Self::LoadAll => "load_all",
            Self::LoadNone => "load_none",
        }
    }

    fn to_initial_load_set(self) -> InitialLoadSet {
        match self {
            Self::LoadAll => InitialLoadSet::LoadAll,
            Self::LoadNone => InitialLoadSet::LoadNone,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum CacheState {
    Cold,
    Warm,
}

impl CacheState {
    const ALL: [Self; 2] = [Self::Cold, Self::Warm];

    fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct SampleGridKey {
    variant: SourceFormatVariant,
    load_policy: LoadPolicyMode,
    cache_state: CacheState,
    repetition: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum MatrixStatus {
    Passed,
    Failed { reasons: Vec<String> },
}

#[derive(Clone, Debug)]
struct MatrixOutcome {
    status: MatrixStatus,
    decision_eligible: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum FixtureOutcome {
    Qualified {
        metadata: FixtureMetadata,
        matrix_status: MatrixStatus,
        decision_eligible: bool,
    },
    QualificationFailed {
        fixture: String,
        stage: String,
        reason: String,
    },
}

impl FixtureOutcome {
    fn fixture_name(&self) -> &str {
        match self {
            Self::Qualified { metadata, .. } => &metadata.fixture,
            Self::QualificationFailed { fixture, .. } => fixture,
        }
    }

    fn is_decision_eligible(&self) -> bool {
        matches!(
            self,
            Self::Qualified {
                decision_eligible: true,
                matrix_status: MatrixStatus::Passed,
                ..
            }
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CanonicalCountsByPolicy {
    load_all: SemanticCounts,
    load_none: SemanticCounts,
}

impl CanonicalCountsByPolicy {
    fn for_policy(&self, load_policy: LoadPolicyMode) -> SemanticCounts {
        match load_policy {
            LoadPolicyMode::LoadAll => self.load_all,
            LoadPolicyMode::LoadNone => self.load_none,
        }
    }
}

/// Optional fault injection used solely by regression tests to verify that
/// preparation failures, active-copy mutations, late counter drift, and
/// equal-count stage mutations persist as invalid records before publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MatrixFaultInjection {
    None,
    FailPrepForVariant(SourceFormatVariant),
    MutateActiveCopyAfterOpen(SourceFormatVariant),
    CorruptActiveCopyBeforeOpen(SourceFormatVariant),
    PerturbRecordedNormalCount {
        variant: SourceFormatVariant,
        load_policy: LoadPolicyMode,
        cache_state: CacheState,
        repetition: usize,
    },
    MutateActualStageValueEqualCount {
        variant: SourceFormatVariant,
        load_policy: LoadPolicyMode,
        cache_state: CacheState,
        repetition: usize,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum SampleStatus {
    Valid,
    Unsupported { reason: String },
    Invalid { reason: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct SemanticCounts {
    prim_count: usize,
    bim_prim_count: usize,
    bim_property_count: usize,
    mesh_count: usize,
    vertex_count: usize,
    face_count: usize,
    index_count: usize,
    normal_count: usize,
    variant_selection_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct PhaseMeasurement {
    duration_ms: f64,
    retained_heap_delta_bytes: i64,
    peak_heap_delta_bytes: u64,
    retained_heap_end_bytes: u64,
    peak_heap_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum PhaseOutcome {
    Measured(PhaseMeasurement),
    Unavailable { reason: String },
}

impl PhaseOutcome {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    fn as_measured(&self) -> Option<&PhaseMeasurement> {
        match self {
            Self::Measured(measurement) => Some(measurement),
            Self::Unavailable { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct FileDigestRecord {
    relative_path: String,
    byte_len: u64,
    blake3: String,
}

#[derive(Clone, Debug, Serialize)]
struct FixtureMetadata {
    fixture: String,
    qualified_load_all_prims: usize,
    qualified_load_none_prims: usize,
    usda_total_bytes: u64,
    usdc_total_bytes: u64,
    usda_files: Vec<FileDigestRecord>,
    usdc_files: Vec<FileDigestRecord>,
}

#[derive(Clone, Debug, Serialize)]
struct SampleRecord {
    fixture: String,
    variant: SourceFormatVariant,
    load_policy: LoadPolicyMode,
    cache_state: CacheState,
    repetition: usize,
    variant_order_position: usize,
    status: SampleStatus,
    sealed_mmap_active: bool,
    mapped_layer_count: usize,
    non_root_usdc_count: usize,
    backing_note: String,
    /// Comparable in-process peak heap delta across `source_capture` and
    /// `stage_open` before exports or qualification (`None` for `LoadNone`).
    bounded_open_peak_heap_bytes: Option<u64>,
    diagnostic_instant_working_set_bytes: Option<u64>,
    diagnostic_process_lifetime_peak_working_set_bytes: Option<u64>,
    diagnostic_process_lifetime_page_faults: Option<u64>,
    os_peak_working_set_eligible_for_decision: bool,
    os_peak_working_set_note: &'static str,
    memory_method: &'static str,
    source_total_bytes: u64,
    usdc_total_bytes: u64,
    semantic: Option<SemanticCounts>,
    unseeded_projected_entities: Option<usize>,
    seeded_projected_entities: Option<usize>,
    seeded_mesh_count: Option<usize>,
    source_capture: Option<PhaseOutcome>,
    stage_open: Option<PhaseOutcome>,
    source_proof_fingerprint: Option<PhaseOutcome>,
    isolated_layer_open: Option<PhaseOutcome>,
    traversal_and_types: Option<PhaseOutcome>,
    selective_bim_read: Option<PhaseOutcome>,
    full_geometry_arrays: Option<PhaseOutcome>,
    headless_projection_unseeded_proxy: Option<PhaseOutcome>,
    headless_projection_seed_setup_proxy: Option<PhaseOutcome>,
    headless_projection_seeded_proxy: Option<PhaseOutcome>,
    canonical_readiness_proxy: Option<PhaseOutcome>,
    full_app_cache_first_activation: PhaseOutcome,
    delivered_gpu_first_frame: PhaseOutcome,
    save_usda: Option<PhaseOutcome>,
    regen_usdc: Option<PhaseOutcome>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct ScalarSummary {
    min: f64,
    median: f64,
    max: f64,
    sample_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct MetricSummary {
    valid_count: usize,
    min_ms: f64,
    median_ms: f64,
    max_ms: f64,
    median_peak_heap_delta_bytes: f64,
    median_retained_heap_delta_bytes: f64,
}

#[derive(Clone, Debug, Serialize)]
struct BucketSummary {
    fixture: String,
    variant: SourceFormatVariant,
    load_policy: LoadPolicyMode,
    cache_state: CacheState,
    total_samples: usize,
    valid_count: usize,
    unsupported_count: usize,
    invalid_count: usize,
    sealed_mmap_active_samples: usize,
    source_total_bytes: u64,
    usdc_total_bytes: u64,
    disk_footprint_ratio: Option<f64>,
    paired_open_composite_diagnostic_ms: Option<ScalarSummary>,
    bounded_open_peak_heap_bytes: Option<ScalarSummary>,
    save_regen_within_sample_ratio_median: Option<f64>,
    save_regen_ratio_of_medians: Option<f64>,
    source_capture: Option<MetricSummary>,
    stage_open: Option<MetricSummary>,
    source_proof_fingerprint: Option<MetricSummary>,
    isolated_layer_open: Option<MetricSummary>,
    traversal_and_types: Option<MetricSummary>,
    selective_bim_read: Option<MetricSummary>,
    full_geometry_arrays: Option<MetricSummary>,
    headless_projection_unseeded_proxy: Option<MetricSummary>,
    headless_projection_seed_setup_proxy: Option<MetricSummary>,
    headless_projection_seeded_proxy: Option<MetricSummary>,
    canonical_readiness_proxy: Option<MetricSummary>,
    save_usda: Option<MetricSummary>,
    regen_usdc: Option<MetricSummary>,
}

#[derive(Clone, Debug, Serialize)]
struct EnvironmentInfo {
    os: &'static str,
    arch: &'static str,
    cpu_parallelism: Option<usize>,
    cpu_identifier: String,
    gpu_note: &'static str,
    build_profile: &'static str,
    git_sha: String,
    git_dirty: Option<bool>,
    openusd_pin_rev: &'static str,
    repetitions: usize,
    isolation_mode: &'static str,
    cache_copy_policy: &'static str,
    variant_order_policy: &'static str,
    heap_scope: &'static str,
    bounded_open_peak_heap_note: &'static str,
    memory_method: &'static str,
    os_peak_working_set_note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct BaselineReport {
    schema: &'static str,
    run_id: String,
    expected_fixtures: Vec<String>,
    decision_eligible: bool,
    environment: EnvironmentInfo,
    fixture_outcomes: BTreeMap<String, FixtureOutcome>,
    samples: Vec<SampleRecord>,
    summaries: Vec<BucketSummary>,
}

struct SampleContext<'a> {
    fixture_kind: FixtureKind,
    variant: SourceFormatVariant,
    load_policy: LoadPolicyMode,
    cache_state: CacheState,
    repetition: usize,
    variant_order_position: usize,
    mapping: &'a FixtureLayerMapping,
    canonical_usda_dir: &'a Path,
    canonical_usda_root: &'a Path,
    expected_canonical_digests: &'a BTreeMap<String, FileDigest>,
    source_dir: &'a Path,
    expected_source_digests: &'a BTreeMap<String, FileDigest>,
    active_dir: &'a Path,
    active_root: &'a Path,
    expected_active_digests: &'a BTreeMap<String, FileDigest>,
    expected_summary: &'a QualifiedSemanticSummary,
    expected_canonical_counts: SemanticCounts,
    source_total_bytes: u64,
    usdc_total_bytes: u64,
}

impl SampleContext<'_> {
    fn label(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.fixture_kind.as_str(),
            self.variant.as_str(),
            self.load_policy.as_str(),
            self.cache_state.as_str()
        )
    }
}

enum OpenedSample {
    Live {
        live: LiveStage,
        source_capture: PhaseOutcome,
        stage_open: PhaseOutcome,
        source_proof_fingerprint: PhaseOutcome,
        bounded_open_peak_heap_bytes: Option<u64>,
        post_open_os_counters: Option<ProcessMemoryCounters>,
        retained_buffers: BTreeMap<PathBuf, SharedBuffer>,
        mapped_layer_count: usize,
        non_root_usdc_count: usize,
        sealed_mmap_active: bool,
        backing_note: String,
    },
    PlainStage {
        stage: Stage,
        stage_open: PhaseOutcome,
        post_open_os_counters: Option<ProcessMemoryCounters>,
    },
}

impl OpenedSample {
    fn stage(&self) -> &Stage {
        match self {
            Self::Live { live, .. } => &live.stage,
            Self::PlainStage { stage, .. } => stage,
        }
    }

    fn as_live(&self) -> Option<&LiveStage> {
        match self {
            Self::Live { live, .. } => Some(live),
            Self::PlainStage { .. } => None,
        }
    }
}

struct TraversalData {
    prim_paths: Vec<openusd::sdf::Path>,
    mesh_paths: Vec<openusd::sdf::Path>,
    variant_selection_count: usize,
}

struct GeometryTotals {
    vertex_count: usize,
    face_count: usize,
    index_count: usize,
    normal_count: usize,
}

struct BackingProvenance {
    sealed_mmap_active: bool,
    mapped_layer_count: usize,
    non_root_usdc_count: usize,
    retained_buffers: BTreeMap<PathBuf, SharedBuffer>,
    note: String,
}

impl SampleRecord {
    fn empty(ctx: &SampleContext<'_>, status: SampleStatus, backing_note: String) -> Self {
        Self {
            fixture: ctx.fixture_kind.as_str().to_owned(),
            variant: ctx.variant,
            load_policy: ctx.load_policy,
            cache_state: ctx.cache_state,
            repetition: ctx.repetition,
            variant_order_position: ctx.variant_order_position,
            status,
            sealed_mmap_active: false,
            mapped_layer_count: 0,
            non_root_usdc_count: 0,
            backing_note,
            bounded_open_peak_heap_bytes: None,
            diagnostic_instant_working_set_bytes: None,
            diagnostic_process_lifetime_peak_working_set_bytes: None,
            diagnostic_process_lifetime_page_faults: None,
            os_peak_working_set_eligible_for_decision: false,
            os_peak_working_set_note: OS_PEAK_WORKING_SET_NOTE,
            memory_method: MEMORY_METHOD_NOTE,
            source_total_bytes: ctx.source_total_bytes,
            usdc_total_bytes: ctx.usdc_total_bytes,
            semantic: None,
            unseeded_projected_entities: None,
            seeded_projected_entities: None,
            seeded_mesh_count: None,
            source_capture: None,
            stage_open: None,
            source_proof_fingerprint: None,
            isolated_layer_open: None,
            traversal_and_types: None,
            selective_bim_read: None,
            full_geometry_arrays: None,
            headless_projection_unseeded_proxy: None,
            headless_projection_seed_setup_proxy: None,
            headless_projection_seeded_proxy: None,
            canonical_readiness_proxy: None,
            full_app_cache_first_activation: PhaseOutcome::unavailable(
                UNAVAILABLE_CACHE_FIRST_ACTIVATION,
            ),
            delivered_gpu_first_frame: PhaseOutcome::unavailable(UNAVAILABLE_DELIVERED_GPU_FRAME),
            save_usda: None,
            regen_usdc: None,
        }
    }

    fn apply_diagnostic_counters(&mut self, counters: Option<ProcessMemoryCounters>) {
        self.diagnostic_instant_working_set_bytes = counters.map(|entry| entry.working_set_bytes);
        self.diagnostic_process_lifetime_peak_working_set_bytes =
            counters.map(|entry| entry.peak_working_set_bytes);
        self.diagnostic_process_lifetime_page_faults = counters.map(|entry| entry.page_faults);
        self.os_peak_working_set_eligible_for_decision = false;
        self.os_peak_working_set_note = OS_PEAK_WORKING_SET_NOTE;
    }

    fn invalid(ctx: &SampleContext<'_>, phase: &str, reason: impl Into<String>) -> Self {
        let message = format!("{phase}: {}", reason.into());
        Self::empty(
            ctx,
            SampleStatus::Invalid { reason: message },
            "invalid".to_owned(),
        )
    }

    fn invalid_for_identity(
        fixture: FixtureKind,
        variant: SourceFormatVariant,
        load_policy: LoadPolicyMode,
        cache_state: CacheState,
        repetition: usize,
        variant_order_position: usize,
        source_total_bytes: u64,
        usdc_total_bytes: u64,
        phase: &str,
        reason: impl Into<String>,
    ) -> Self {
        let message = format!("{phase}: {}", reason.into());
        Self {
            fixture: fixture.as_str().to_owned(),
            variant,
            load_policy,
            cache_state,
            repetition,
            variant_order_position,
            status: SampleStatus::Invalid { reason: message },
            sealed_mmap_active: false,
            mapped_layer_count: 0,
            non_root_usdc_count: 0,
            backing_note: "invalid".to_owned(),
            bounded_open_peak_heap_bytes: None,
            diagnostic_instant_working_set_bytes: None,
            diagnostic_process_lifetime_peak_working_set_bytes: None,
            diagnostic_process_lifetime_page_faults: None,
            os_peak_working_set_eligible_for_decision: false,
            os_peak_working_set_note: OS_PEAK_WORKING_SET_NOTE,
            memory_method: MEMORY_METHOD_NOTE,
            source_total_bytes,
            usdc_total_bytes,
            semantic: None,
            unseeded_projected_entities: None,
            seeded_projected_entities: None,
            seeded_mesh_count: None,
            source_capture: None,
            stage_open: None,
            source_proof_fingerprint: None,
            isolated_layer_open: None,
            traversal_and_types: None,
            selective_bim_read: None,
            full_geometry_arrays: None,
            headless_projection_unseeded_proxy: None,
            headless_projection_seed_setup_proxy: None,
            headless_projection_seeded_proxy: None,
            canonical_readiness_proxy: None,
            full_app_cache_first_activation: PhaseOutcome::unavailable(
                UNAVAILABLE_CACHE_FIRST_ACTIVATION,
            ),
            delivered_gpu_first_frame: PhaseOutcome::unavailable(UNAVAILABLE_DELIVERED_GPU_FRAME),
            save_usda: None,
            regen_usdc: None,
        }
    }

    fn unsupported(ctx: &SampleContext<'_>, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self::empty(
            ctx,
            SampleStatus::Unsupported {
                reason: reason.clone(),
            },
            reason,
        )
    }
}

fn measure_phase<T>(operation: impl FnOnce() -> Result<T>) -> Result<(T, PhaseMeasurement)> {
    let start_bytes = ALLOCATOR.reset_peak();
    let started = Instant::now();
    let value = operation()?;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (end_bytes, peak_bytes) = ALLOCATOR.snapshot();
    let retained_delta = i128::from(end_bytes) - i128::from(start_bytes);
    let retained_heap_delta_bytes =
        retained_delta.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let peak_heap_delta_bytes = peak_bytes.saturating_sub(start_bytes);
    Ok((
        value,
        PhaseMeasurement {
            duration_ms,
            retained_heap_delta_bytes,
            peak_heap_delta_bytes,
            retained_heap_end_bytes: end_bytes,
            peak_heap_bytes: peak_bytes,
        },
    ))
}

fn configured_repetitions() -> usize {
    match std::env::var(REPS_ENV) {
        Ok(raw) => {
            let trimmed = raw.trim();
            let parsed = trimmed
                .parse::<usize>()
                .unwrap_or_else(|err| panic!("invalid {REPS_ENV}={raw:?}: {err}"));
            assert!(parsed >= 1, "{REPS_ENV} must be >= 1, got {parsed}");
            parsed
        }
        Err(_) => DEFAULT_REPS,
    }
}

fn output_required() -> bool {
    std::env::var(REQUIRE_OUT_ENV)
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

fn resolve_output_path(explicit_output_path: Option<&Path>) -> Result<Option<PathBuf>> {
    let resolved = explicit_output_path
        .map(Path::to_path_buf)
        .or_else(configured_output_path);
    if output_required() && resolved.is_none() {
        return Err(anyhow!(
            "{REQUIRE_OUT_ENV} requires an explicit output path via parameter or {OUT_ENV}"
        ));
    }
    Ok(resolved)
}

fn git_sha() -> String {
    match Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => "unknown".to_owned(),
    }
}

fn git_dirty() -> Option<bool> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| !String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

fn cpu_identifier() -> String {
    #[cfg(windows)]
    if let Ok(value) = std::env::var("PROCESSOR_IDENTIFIER") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            if let Some(rest) = line.strip_prefix("model name")
                && let Some((_, value)) = rest.split_once(':')
            {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    "unknown".to_owned()
}

fn environment_info(repetitions: usize) -> EnvironmentInfo {
    EnvironmentInfo {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        cpu_parallelism: std::thread::available_parallelism()
            .ok()
            .map(std::num::NonZeroUsize::get),
        cpu_identifier: cpu_identifier(),
        gpu_note: GPU_NOTE,
        build_profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        git_sha: git_sha(),
        git_dirty: git_dirty(),
        openusd_pin_rev: OPENUSD_PIN_REV,
        repetitions,
        isolation_mode: ISOLATION_MODE,
        cache_copy_policy: CACHE_COPY_POLICY,
        variant_order_policy: VARIANT_ORDER_POLICY,
        heap_scope: HEAP_SCOPE_NOTE,
        bounded_open_peak_heap_note: BOUNDED_OPEN_PEAK_HEAP_NOTE,
        memory_method: MEMORY_METHOD_NOTE,
        os_peak_working_set_note: OS_PEAK_WORKING_SET_NOTE,
    }
}

fn to_digest_records(digests: &BTreeMap<String, FileDigest>) -> (Vec<FileDigestRecord>, u64) {
    let mut records = Vec::with_capacity(digests.len());
    let mut total_bytes = 0u64;
    for (relative_path, digest) in digests {
        total_bytes = total_bytes.saturating_add(digest.byte_len);
        records.push(FileDigestRecord {
            relative_path: relative_path.clone(),
            byte_len: digest.byte_len,
            blake3: digest.blake3_hex.clone(),
        });
    }
    (records, total_bytes)
}

fn build_fixture_metadata(pair: &QualifiedFixturePair) -> FixtureMetadata {
    let (usda_files, usda_total_bytes) = to_digest_records(&pair.usda_digests);
    let (usdc_files, usdc_total_bytes) = to_digest_records(&pair.usdc_digests);
    FixtureMetadata {
        fixture: pair.kind.as_str().to_owned(),
        qualified_load_all_prims: pair.report.load_all.prim_count,
        qualified_load_none_prims: pair.report.load_none.prim_count,
        usda_total_bytes,
        usdc_total_bytes,
        usda_files,
        usdc_files,
    }
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)
        .with_context(|| format!("create directory {}", destination.display()))?;
    for entry in fs::read_dir(source).with_context(|| format!("read {}", source.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", source.display()))?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn build_headless_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<Image>()
        .init_asset::<StandardMaterial>()
        .add_plugins(UsdPlugin);
    app
}

fn inspect_backing_provenance(
    variant: SourceFormatVariant,
    live: &LiveStage,
    root_path: &Path,
) -> Result<BackingProvenance, SampleStatus> {
    let canonical_root = canonicalize_or_self(root_path);
    let Some(files) = live.opened_source_files() else {
        return match variant {
            SourceFormatVariant::UsdcSealedMmap => Err(SampleStatus::Unsupported {
                reason: "sealed mmap backing could not be verified: no opened source files exposed"
                    .to_owned(),
            }),
            SourceFormatVariant::UsdaOwned | SourceFormatVariant::UsdcOwned => {
                Ok(BackingProvenance {
                    sealed_mmap_active: false,
                    mapped_layer_count: 0,
                    non_root_usdc_count: 0,
                    retained_buffers: BTreeMap::new(),
                    note: "owned_buffer_variant_no_source_files".to_owned(),
                })
            }
        };
    };

    let mut non_root_usdc_count = 0usize;
    let mut non_root_mapped_count = 0usize;
    let mut total_mapped_count = 0usize;
    for (path, buffer) in &files {
        let canonical_layer = canonicalize_or_self(path);
        let is_usdc = canonical_layer
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("usdc"));
        let is_mapped = buffer.is_mapping();
        if is_mapped {
            total_mapped_count += 1;
        }
        if canonical_layer != canonical_root && is_usdc {
            non_root_usdc_count += 1;
            if is_mapped {
                non_root_mapped_count += 1;
            }
        }
    }

    match variant {
        SourceFormatVariant::UsdcSealedMmap => {
            if non_root_usdc_count == 0 {
                return Err(SampleStatus::Unsupported {
                    reason: "no non-root .usdc dependencies eligible for sealed mmap".to_owned(),
                });
            }
            if non_root_mapped_count != non_root_usdc_count {
                return Err(SampleStatus::Unsupported {
                    reason: format!(
                        "sealed mmap did not activate for all non-root .usdc layers ({non_root_mapped_count}/{non_root_usdc_count})"
                    ),
                });
            }
            Ok(BackingProvenance {
                sealed_mmap_active: true,
                mapped_layer_count: non_root_mapped_count,
                non_root_usdc_count,
                retained_buffers: files,
                note: format!(
                    "mapped_{non_root_mapped_count}_of_{non_root_usdc_count}_non_root_usdc"
                ),
            })
        }
        SourceFormatVariant::UsdaOwned | SourceFormatVariant::UsdcOwned => {
            if total_mapped_count > 0 {
                return Err(SampleStatus::Invalid {
                    reason: format!(
                        "owned variant {} unexpectedly received {total_mapped_count} mapped layer(s)",
                        variant.as_str()
                    ),
                });
            }
            Ok(BackingProvenance {
                sealed_mmap_active: false,
                mapped_layer_count: 0,
                non_root_usdc_count,
                retained_buffers: BTreeMap::new(),
                note: "owned_buffer_verified_zero_mapped_layers".to_owned(),
            })
        }
    }
}

fn open_and_prove_sample(ctx: &SampleContext<'_>) -> Result<OpenedSample, SampleRecord> {
    match ctx.load_policy {
        LoadPolicyMode::LoadNone => {
            if ctx.variant == SourceFormatVariant::UsdcSealedMmap {
                return Err(SampleRecord::unsupported(ctx, UNAVAILABLE_SEALED_LOAD_NONE));
            }
            let (stage, stage_open) = measure_phase(|| {
                open_stage(ctx.active_root, ctx.load_policy.to_initial_load_set())
            })
            .map_err(|err| SampleRecord::invalid(ctx, "stage_open", format!("{err:#}")))?;
            let post_open_os_counters = ProcessMemoryCounters::read();
            Ok(OpenedSample::PlainStage {
                stage,
                stage_open: PhaseOutcome::Measured(stage_open),
                post_open_os_counters,
            })
        }
        LoadPolicyMode::LoadAll => {
            // Reset allocator peak immediately before source_capture so the
            // bounded open peak spans capture + stage_open prior to exports or
            // qualification.
            let span_baseline = ALLOCATOR.reset_peak();
            let (prepared, capture_meas) =
                measure_phase(|| PreparedDocumentSource::capture(ctx.active_root)).map_err(
                    |err| SampleRecord::invalid(ctx, "source_capture", format!("{err:#}")),
                )?;
            let mapping_root =
                (ctx.variant == SourceFormatVariant::UsdcSealedMmap).then_some(ctx.active_dir);
            let (live, open_meas) = measure_phase(|| {
                LiveStage::open_prepared_document(ctx.active_root, prepared, mapping_root)
            })
            .map_err(|err| SampleRecord::invalid(ctx, "stage_open", format!("{err:#}")))?;
            let (_, post_open_peak) = ALLOCATOR.snapshot();
            let span_peak = capture_meas
                .peak_heap_bytes
                .max(open_meas.peak_heap_bytes)
                .max(post_open_peak);
            let bounded_open_peak_heap_bytes = Some(span_peak.saturating_sub(span_baseline));
            let post_open_os_counters = ProcessMemoryCounters::read();

            let provenance = inspect_backing_provenance(ctx.variant, &live, ctx.active_root)
                .map_err(|status| {
                    let mut record =
                        SampleRecord::empty(ctx, status, "provenance_check_failed".to_owned());
                    record.bounded_open_peak_heap_bytes = bounded_open_peak_heap_bytes;
                    record.apply_diagnostic_counters(post_open_os_counters);
                    record.source_capture = Some(PhaseOutcome::Measured(capture_meas.clone()));
                    record.stage_open = Some(PhaseOutcome::Measured(open_meas.clone()));
                    record
                })?;
            let (_digest, proof_meas) = measure_phase(|| -> Result<blake3::Hash> {
                let proof = live.opened_source_proof()?;
                let serialized = serde_json::to_vec(&proof.fingerprint())?;
                Ok(blake3::hash(&serialized))
            })
            .map_err(|err| {
                let mut record =
                    SampleRecord::invalid(ctx, "source_proof_fingerprint", format!("{err:#}"));
                record.bounded_open_peak_heap_bytes = bounded_open_peak_heap_bytes;
                record.apply_diagnostic_counters(post_open_os_counters);
                record.source_capture = Some(PhaseOutcome::Measured(capture_meas.clone()));
                record.stage_open = Some(PhaseOutcome::Measured(open_meas.clone()));
                record
            })?;
            Ok(OpenedSample::Live {
                live,
                source_capture: PhaseOutcome::Measured(capture_meas),
                stage_open: PhaseOutcome::Measured(open_meas),
                source_proof_fingerprint: PhaseOutcome::Measured(proof_meas),
                bounded_open_peak_heap_bytes,
                post_open_os_counters,
                retained_buffers: provenance.retained_buffers,
                mapped_layer_count: provenance.mapped_layer_count,
                non_root_usdc_count: provenance.non_root_usdc_count,
                sealed_mmap_active: provenance.sealed_mmap_active,
                backing_note: provenance.note,
            })
        }
    }
}

fn measure_isolated_layer_open(
    ctx: &SampleContext<'_>,
    retained_buffers: &BTreeMap<PathBuf, SharedBuffer>,
) -> Result<PhaseMeasurement> {
    let canonical_root = canonicalize_or_self(ctx.active_root);
    let layer_paths: Vec<PathBuf> = ctx
        .mapping
        .layer_pairs()
        .map(|(_, usda_rel, usdc_rel)| {
            let rel = match ctx.variant.format() {
                LayerFormat::Usda => usda_rel,
                LayerFormat::Usdc => usdc_rel,
            };
            ctx.active_dir.join(rel)
        })
        .collect();

    let (_, measurement) = measure_phase(|| -> Result<usize> {
        let mut count = 0usize;
        for path in &layer_paths {
            match ctx.variant {
                SourceFormatVariant::UsdaOwned => {
                    let _data = usda::read_file(path)
                        .with_context(|| format!("read usda layer {}", path.display()))?;
                }
                SourceFormatVariant::UsdcOwned => {
                    let bytes = fs::read(path)
                        .with_context(|| format!("read usdc bytes {}", path.display()))?;
                    let _data = CrateData::open(AssetBuffer::Owned(bytes), true)
                        .with_context(|| format!("open owned usdc layer {}", path.display()))?;
                }
                SourceFormatVariant::UsdcSealedMmap => {
                    let canonical_layer = canonicalize_or_self(path);
                    let buffer = if canonical_layer != canonical_root {
                        let shared = retained_buffers
                            .iter()
                            .find(|(key, _)| canonicalize_or_self(key) == canonical_layer)
                            .map(|(_, buffer)| buffer)
                            .with_context(|| {
                                format!(
                                    "missing retained sealed buffer for non-root layer {}",
                                    path.display()
                                )
                            })?;
                        ensure!(
                            shared.is_mapping(),
                            "non-root layer {} is not memory-mapped",
                            path.display()
                        );
                        AssetBuffer::Shared(shared.clone())
                    } else {
                        AssetBuffer::Owned(
                            fs::read(path)
                                .with_context(|| format!("read root usdc {}", path.display()))?,
                        )
                    };
                    let _data = CrateData::open(buffer, true)
                        .with_context(|| format!("open sealed usdc layer {}", path.display()))?;
                }
            }
            count += 1;
        }
        Ok(count)
    })?;
    Ok(measurement)
}

fn count_traversal_and_types(stage: &Stage) -> Result<TraversalData> {
    let prim_paths = collect_prim_paths(stage)?;
    let mut mesh_paths = Vec::new();
    let mut variant_selection_count = 0usize;
    for path in &prim_paths {
        let prim = stage
            .prim(path.clone())
            .with_context(|| format!("lookup composed prim {path}"))?;
        let type_name = prim
            .type_name()
            .with_context(|| format!("read type_name for prim {path}"))?;
        if type_name
            .as_ref()
            .is_some_and(|token| token.as_str() == "Mesh")
        {
            mesh_paths.push(path.clone());
        }
        let variant_set_names = prim
            .variant_sets()
            .names()
            .with_context(|| format!("read variant set names for prim {path}"))?;
        for name in variant_set_names {
            if prim
                .variant_sets()
                .get(&name)
                .selection()
                .with_context(|| {
                    format!("read variant selection for prim {path} variantSet {name}")
                })?
                .is_some()
            {
                variant_selection_count += 1;
            }
        }
    }
    Ok(TraversalData {
        prim_paths,
        mesh_paths,
        variant_selection_count,
    })
}

fn measure_traversal_and_types(stage: &Stage) -> Result<(TraversalData, PhaseMeasurement)> {
    measure_phase(|| count_traversal_and_types(stage))
}

fn count_selective_bim_read(
    stage: &Stage,
    prim_paths: &[openusd::sdf::Path],
    semantic_config: &SemanticConfig,
) -> Result<(usize, usize)> {
    let mut bim_prims = 0usize;
    let mut property_count = 0usize;
    for path in prim_paths {
        let (_, props) = usd_semantic::extract_metadata(stage, path, semantic_config)?;
        if !props.is_empty() {
            bim_prims += 1;
            property_count += props.len();
        }
    }
    Ok((bim_prims, property_count))
}

fn measure_selective_bim_read(
    stage: &Stage,
    prim_paths: &[openusd::sdf::Path],
    semantic_config: &SemanticConfig,
) -> Result<((usize, usize), PhaseMeasurement)> {
    measure_phase(|| count_selective_bim_read(stage, prim_paths, semantic_config))
}

fn count_full_geometry_arrays(
    stage: &Stage,
    mesh_paths: &[openusd::sdf::Path],
) -> Result<GeometryTotals> {
    let mut totals = GeometryTotals {
        vertex_count: 0,
        face_count: 0,
        index_count: 0,
        normal_count: 0,
    };
    for path in mesh_paths {
        let prim = stage
            .prim(path.clone())
            .with_context(|| format!("lookup mesh prim {path}"))?;
        let pts = prim
            .attribute("points")
            .get::<Vec<Vec3f>>()
            .with_context(|| format!("decode points on mesh {path}"))?
            .with_context(|| format!("missing required points attribute on mesh {path}"))?;
        totals.vertex_count += pts.len();
        let counts = prim
            .attribute("faceVertexCounts")
            .get::<Vec<i32>>()
            .with_context(|| format!("decode faceVertexCounts on mesh {path}"))?
            .with_context(|| {
                format!("missing required faceVertexCounts attribute on mesh {path}")
            })?;
        totals.face_count += counts.len();
        let idx = prim
            .attribute("faceVertexIndices")
            .get::<Vec<i32>>()
            .with_context(|| format!("decode faceVertexIndices on mesh {path}"))?
            .with_context(|| {
                format!("missing required faceVertexIndices attribute on mesh {path}")
            })?;
        totals.index_count += idx.len();
        if let Some(nrm) = prim
            .attribute("normals")
            .get::<Vec<Vec3f>>()
            .with_context(|| format!("decode normals on mesh {path}"))?
        {
            totals.normal_count += nrm.len();
        }
    }
    Ok(totals)
}

fn measure_full_geometry_arrays(
    stage: &Stage,
    mesh_paths: &[openusd::sdf::Path],
) -> Result<(GeometryTotals, PhaseMeasurement)> {
    measure_phase(|| count_full_geometry_arrays(stage, mesh_paths))
}

fn compute_canonical_semantic_counts(
    canonical_root: &Path,
    load_set: InitialLoadSet,
) -> Result<SemanticCounts> {
    let stage = open_stage(canonical_root, load_set).with_context(|| {
        format!(
            "open canonical stage {} ({load_set:?}) for semantic count witness",
            canonical_root.display()
        )
    })?;
    let traversal = count_traversal_and_types(&stage)?;
    let semantic_config = SemanticConfig::default();
    let (bim_prim_count, bim_property_count) =
        count_selective_bim_read(&stage, &traversal.prim_paths, &semantic_config)?;
    let geometry = count_full_geometry_arrays(&stage, &traversal.mesh_paths)?;
    Ok(SemanticCounts {
        prim_count: traversal.prim_paths.len(),
        bim_prim_count,
        bim_property_count,
        mesh_count: traversal.mesh_paths.len(),
        vertex_count: geometry.vertex_count,
        face_count: geometry.face_count,
        index_count: geometry.index_count,
        normal_count: geometry.normal_count,
        variant_selection_count: traversal.variant_selection_count,
    })
}

fn compute_canonical_counts_by_policy(canonical_root: &Path) -> Result<CanonicalCountsByPolicy> {
    Ok(CanonicalCountsByPolicy {
        load_all: compute_canonical_semantic_counts(canonical_root, InitialLoadSet::LoadAll)?,
        load_none: compute_canonical_semantic_counts(canonical_root, InitialLoadSet::LoadNone)?,
    })
}

fn check_semantic_counts_equal(
    label: &str,
    expected: SemanticCounts,
    actual: SemanticCounts,
) -> Result<()> {
    let fields: [(&str, usize, usize); 9] = [
        ("prim_count", expected.prim_count, actual.prim_count),
        ("mesh_count", expected.mesh_count, actual.mesh_count),
        ("vertex_count", expected.vertex_count, actual.vertex_count),
        ("face_count", expected.face_count, actual.face_count),
        ("index_count", expected.index_count, actual.index_count),
        ("normal_count", expected.normal_count, actual.normal_count),
        (
            "bim_prim_count",
            expected.bim_prim_count,
            actual.bim_prim_count,
        ),
        (
            "bim_property_count",
            expected.bim_property_count,
            actual.bim_property_count,
        ),
        (
            "variant_selection_count",
            expected.variant_selection_count,
            actual.variant_selection_count,
        ),
    ];
    let mismatches: Vec<String> = fields
        .into_iter()
        .filter(|(_, exp_val, act_val)| act_val != exp_val)
        .map(|(field_name, exp_val, act_val)| {
            format!("{field_name} (expected {exp_val}, actual {act_val})")
        })
        .collect();
    if !mismatches.is_empty() {
        return Err(anyhow!(
            "{label}: semantic count mismatch: {}",
            mismatches.join(", ")
        ));
    }
    Ok(())
}

fn populate_required_mesh_seeds(
    stage: &Stage,
    mesh_paths: &[openusd::sdf::Path],
    seed: &mut ProjectionSeed,
    meshes: &mut Assets<Mesh>,
) -> Result<usize> {
    let mut seeded = 0usize;
    for path in mesh_paths {
        let read = read_mesh(stage, path)
            .with_context(|| format!("read mesh {path} to populate ProjectionSeed"))?
            .with_context(|| {
                format!("required mesh {path} missing or unreadable for ProjectionSeed")
            })?;
        let mesh = mesh_from_usd(&read);
        let handle = meshes.add(mesh);
        let local_extent = read.extent.map(|[min, max]| (min, max));
        seed.insert_mesh(path.as_str(), handle, local_extent);
        seeded += 1;
    }
    ensure!(
        seeded == mesh_paths.len(),
        "seeded mesh count ({seeded}) did not match required mesh count ({})",
        mesh_paths.len()
    );
    Ok(seeded)
}

fn measure_projection_unseeded(live: &LiveStage) -> Result<(usize, PhaseMeasurement)> {
    let mut app = build_headless_app();
    measure_phase(|| -> Result<usize> {
        let mut map = PrimEntities::default();
        project_stage(app.world_mut(), live, &mut map);
        Ok(map.len())
    })
}

fn measure_projection_seeded(
    live: &LiveStage,
    required_mesh_paths: &[openusd::sdf::Path],
) -> Result<(usize, usize, PhaseMeasurement, PhaseMeasurement)> {
    let mut app = build_headless_app();
    let (seeded_count, seed_setup_meas) = measure_phase(|| {
        app.world_mut()
            .resource_scope(|world, mut seed: Mut<'_, ProjectionSeed>| {
                world.resource_scope(|_, mut meshes: Mut<'_, Assets<Mesh>>| {
                    populate_required_mesh_seeds(
                        &live.stage,
                        required_mesh_paths,
                        &mut seed,
                        &mut meshes,
                    )
                })
            })
    })?;
    ensure!(
        seeded_count == required_mesh_paths.len(),
        "seeded mesh count ({seeded_count}) did not match required mesh count ({})",
        required_mesh_paths.len()
    );

    let (projected_entities, proj_meas) = measure_phase(|| -> Result<usize> {
        let mut map = PrimEntities::default();
        project_stage(app.world_mut(), live, &mut map);
        Ok(map.len())
    })?;
    Ok((projected_entities, seeded_count, seed_setup_meas, proj_meas))
}

fn measure_canonical_readiness_proxy(
    live: &LiveStage,
    has_sealed_proof: bool,
    prim_paths: &[openusd::sdf::Path],
    semantic_config: &SemanticConfig,
) -> Result<PhaseMeasurement> {
    let (_, measurement) = measure_phase(|| -> Result<usize> {
        if has_sealed_proof {
            let _proof = live.opened_source_proof()?;
        }
        let mut ready_properties = 0usize;
        for path in prim_paths {
            let (_, props) = usd_semantic::extract_metadata(&live.stage, path, semantic_config)?;
            ready_properties += props.len();
        }
        Ok(ready_properties)
    })?;
    Ok(measurement)
}

fn qualify_actual_open_stage(
    ctx: &SampleContext<'_>,
    actual_stage: &Stage,
    semantic: &SemanticCounts,
) -> Result<()> {
    let load_set = ctx.load_policy.to_initial_load_set();
    let canonical_ref_stage = open_stage(ctx.canonical_usda_root, load_set)?;
    let actual_map = ctx
        .mapping
        .export_map(ctx.variant.format(), LayerFormat::Usda);
    let canonical_map = ctx.mapping.export_map(LayerFormat::Usda, LayerFormat::Usda);
    let label = ctx.label();
    let qualified_summary = compare_stage_values(
        actual_stage,
        &canonical_ref_stage,
        load_set,
        &label,
        &actual_map,
        &canonical_map,
    )?;
    ensure!(
        qualified_summary == *ctx.expected_summary,
        "{label}: actual-stage summary {qualified_summary:?} differed from initial fixture qualification {:?}",
        ctx.expected_summary
    );
    check_semantic_counts_equal(&label, ctx.expected_canonical_counts, *semantic)?;
    Ok(())
}

fn measure_and_verify_export(
    ctx: &SampleContext<'_>,
    stage: &Stage,
    target_format: LayerFormat,
) -> Result<PhaseOutcome> {
    if ctx.load_policy == LoadPolicyMode::LoadNone {
        return Ok(PhaseOutcome::unavailable(UNAVAILABLE_LOAD_NONE_EXPORT));
    }
    let out_temp = TempDir::new().context("create temporary export directory")?;
    let source_format = ctx.variant.format();
    let export_map = ctx.mapping.export_map(source_format, target_format);
    let (_exported_root, measurement) = measure_phase(|| {
        export_stage_to_format(stage, &export_map, out_temp.path(), target_format)
    })?;

    // Independently verify every exported layer's authored specs and both
    // composed load policies outside the timed block.
    let label = format!("{}_export_{}", ctx.label(), target_format.as_str());
    let _report = qualify_exported_directory(
        &label,
        ctx.canonical_usda_dir,
        out_temp.path(),
        target_format,
        ctx.mapping,
    )
    .with_context(|| {
        format!("exported {target_format:?} failed full authored/composed qualification")
    })?;
    Ok(PhaseOutcome::Measured(measurement))
}

fn execute_sample_body(
    ctx: &SampleContext<'_>,
    fault_injection: MatrixFaultInjection,
) -> SampleRecord {
    if let Err(err) = verify_directory_digests(ctx.active_dir, ctx.expected_active_digests) {
        return SampleRecord::invalid(
            ctx,
            "active_copy_pre_check",
            format!("measured active fixture directory mutated before read: {err:#}"),
        );
    }

    let opened = match open_and_prove_sample(ctx) {
        Ok(opened) => opened,
        Err(record) => return record,
    };

    if matches!(
        fault_injection,
        MatrixFaultInjection::MutateActiveCopyAfterOpen(target)
            if target == ctx.variant && ctx.cache_state == CacheState::Cold
    ) && let Ok(mut bytes) = fs::read(ctx.active_root)
    {
        bytes.push(0xAA);
        let _ = fs::write(ctx.active_root, bytes);
    }

    let (
        source_capture,
        stage_open,
        source_proof_fingerprint,
        bounded_open_peak_heap_bytes,
        post_open_os_counters,
        sealed_mmap_active,
        mapped_layer_count,
        non_root_usdc_count,
        backing_note,
        empty_buffers,
    ) = match &opened {
        OpenedSample::Live {
            source_capture,
            stage_open,
            source_proof_fingerprint,
            bounded_open_peak_heap_bytes,
            post_open_os_counters,
            mapped_layer_count,
            non_root_usdc_count,
            sealed_mmap_active,
            backing_note,
            ..
        } => (
            source_capture.clone(),
            stage_open.clone(),
            source_proof_fingerprint.clone(),
            *bounded_open_peak_heap_bytes,
            *post_open_os_counters,
            *sealed_mmap_active,
            *mapped_layer_count,
            *non_root_usdc_count,
            backing_note.clone(),
            BTreeMap::new(),
        ),
        OpenedSample::PlainStage {
            stage_open,
            post_open_os_counters,
            ..
        } => (
            PhaseOutcome::unavailable(UNAVAILABLE_LOAD_NONE_CAPTURE),
            stage_open.clone(),
            PhaseOutcome::unavailable(UNAVAILABLE_LOAD_NONE_PROOF),
            None,
            *post_open_os_counters,
            false,
            0,
            0,
            "load_none_owned_plain_stage".to_owned(),
            BTreeMap::new(),
        ),
    };
    let retained_buffers = match &opened {
        OpenedSample::Live {
            retained_buffers, ..
        } => retained_buffers,
        OpenedSample::PlainStage { .. } => &empty_buffers,
    };

    let mut record = SampleRecord::empty(ctx, SampleStatus::Valid, backing_note);
    record.sealed_mmap_active = sealed_mmap_active;
    record.mapped_layer_count = mapped_layer_count;
    record.non_root_usdc_count = non_root_usdc_count;
    record.bounded_open_peak_heap_bytes = bounded_open_peak_heap_bytes;
    record.apply_diagnostic_counters(post_open_os_counters);
    record.source_capture = Some(source_capture);
    record.stage_open = Some(stage_open);
    record.source_proof_fingerprint = Some(source_proof_fingerprint);

    let isolated_layer_open = match measure_isolated_layer_open(ctx, retained_buffers) {
        Ok(meas) => PhaseOutcome::Measured(meas),
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("isolated_layer_open: {err:#}"),
            };
            return record;
        }
    };
    record.isolated_layer_open = Some(isolated_layer_open);

    let stage = opened.stage();
    let (traversal, traversal_meas) = match measure_traversal_and_types(stage) {
        Ok(result) => result,
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("traversal_and_types: {err:#}"),
            };
            return record;
        }
    };
    record.traversal_and_types = Some(PhaseOutcome::Measured(traversal_meas));

    let semantic_config = SemanticConfig::default();
    let ((bim_prim_count, bim_property_count), bim_meas) =
        match measure_selective_bim_read(stage, &traversal.prim_paths, &semantic_config) {
            Ok(result) => result,
            Err(err) => {
                record.status = SampleStatus::Invalid {
                    reason: format!("selective_bim_read: {err:#}"),
                };
                return record;
            }
        };
    record.selective_bim_read = Some(PhaseOutcome::Measured(bim_meas));

    let (geometry, geom_meas) = match measure_full_geometry_arrays(stage, &traversal.mesh_paths) {
        Ok(result) => result,
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("full_geometry_arrays: {err:#}"),
            };
            return record;
        }
    };
    record.full_geometry_arrays = Some(PhaseOutcome::Measured(geom_meas));

    let semantic = SemanticCounts {
        prim_count: traversal.prim_paths.len(),
        bim_prim_count,
        bim_property_count,
        mesh_count: traversal.mesh_paths.len(),
        vertex_count: geometry.vertex_count,
        face_count: geometry.face_count,
        index_count: geometry.index_count,
        normal_count: geometry.normal_count,
        variant_selection_count: traversal.variant_selection_count,
    };
    record.semantic = Some(semantic);

    // Reuse the already-opened sealed LiveStage for LoadAll; wrap PlainStage only for LoadNone.
    let owned_plain_live = opened
        .as_live()
        .is_none()
        .then(|| LiveStage::new(stage.clone()));
    let Some(projection_live) = opened.as_live().or(owned_plain_live.as_ref()) else {
        record.status = SampleStatus::Invalid {
            reason: "projection_stage: internal error missing stage".to_owned(),
        };
        return record;
    };

    let required_mesh_paths = match expected_mesh_paths(&projection_live.stage) {
        Ok(paths) => paths,
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("expected_mesh_paths: {err:#}"),
            };
            return record;
        }
    };

    let (unseeded_entities, unseeded_meas) = match measure_projection_unseeded(projection_live) {
        Ok(result) => result,
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("headless_projection_unseeded_proxy: {err:#}"),
            };
            return record;
        }
    };
    record.unseeded_projected_entities = Some(unseeded_entities);
    record.headless_projection_unseeded_proxy = Some(PhaseOutcome::Measured(unseeded_meas));

    let (seeded_entities, seeded_mesh_count, seed_setup_meas, seeded_meas) =
        match measure_projection_seeded(projection_live, &required_mesh_paths) {
            Ok(result) => result,
            Err(err) => {
                record.status = SampleStatus::Invalid {
                    reason: format!("headless_projection_seeded_proxy: {err:#}"),
                };
                return record;
            }
        };
    record.seeded_projected_entities = Some(seeded_entities);
    record.seeded_mesh_count = Some(seeded_mesh_count);
    record.headless_projection_seed_setup_proxy = Some(PhaseOutcome::Measured(seed_setup_meas));
    record.headless_projection_seeded_proxy = Some(PhaseOutcome::Measured(seeded_meas));

    if unseeded_entities != seeded_entities || unseeded_entities < required_mesh_paths.len() {
        record.status = SampleStatus::Invalid {
            reason: format!(
                "projection_entity_mismatch: unseeded={unseeded_entities}, seeded={seeded_entities}, required_meshes={}",
                required_mesh_paths.len()
            ),
        };
        return record;
    }

    let readiness_proxy = match measure_canonical_readiness_proxy(
        projection_live,
        opened.as_live().is_some(),
        &traversal.prim_paths,
        &semantic_config,
    ) {
        Ok(meas) => PhaseOutcome::Measured(meas),
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("canonical_readiness_proxy: {err:#}"),
            };
            return record;
        }
    };
    record.canonical_readiness_proxy = Some(readiness_proxy);

    // Qualify the actual open stage outside timed phases before running exports.
    if let Err(err) = qualify_actual_open_stage(ctx, stage, &semantic) {
        record.status = SampleStatus::Invalid {
            reason: format!("actual_stage_qualification: {err:#}"),
        };
        return record;
    }

    let save_usda = match measure_and_verify_export(ctx, stage, LayerFormat::Usda) {
        Ok(outcome) => outcome,
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("save_usda: {err:#}"),
            };
            return record;
        }
    };
    record.save_usda = Some(save_usda);

    let regen_usdc = match measure_and_verify_export(ctx, stage, LayerFormat::Usdc) {
        Ok(outcome) => outcome,
        Err(err) => {
            record.status = SampleStatus::Invalid {
                reason: format!("regen_usdc: {err:#}"),
            };
            return record;
        }
    };
    record.regen_usdc = Some(regen_usdc);

    drop(owned_plain_live);
    drop(opened);
    record
}

fn reconcile_digest_checks(ctx: &SampleContext<'_>, mut record: SampleRecord) -> SampleRecord {
    let mut integrity_errors = Vec::new();
    if let Err(err) = verify_directory_digests(ctx.active_dir, ctx.expected_active_digests) {
        integrity_errors.push(format!(
            "active fixture directory mutated during sample: {err:#}"
        ));
    }
    if let Err(err) = verify_directory_digests(ctx.source_dir, ctx.expected_source_digests) {
        integrity_errors.push(format!(
            "source fixture directory mutated during sample: {err:#}"
        ));
    }
    if let Err(err) =
        verify_directory_digests(ctx.canonical_usda_dir, ctx.expected_canonical_digests)
    {
        integrity_errors.push(format!(
            "canonical usda directory mutated during sample: {err:#}"
        ));
    }
    if !integrity_errors.is_empty() {
        let integrity_summary = integrity_errors.join("; ");
        let combined_reason = match &record.status {
            SampleStatus::Valid => integrity_summary,
            SampleStatus::Unsupported { reason } | SampleStatus::Invalid { reason } => {
                format!("{reason}; integrity violation: {integrity_summary}")
            }
        };
        record.status = SampleStatus::Invalid {
            reason: combined_reason,
        };
        record.backing_note = "integrity_digest_mismatch".to_owned();
    }
    record
}

fn run_single_sample(
    ctx: &SampleContext<'_>,
    fault_injection: MatrixFaultInjection,
) -> SampleRecord {
    let record = execute_sample_body(ctx, fault_injection);
    // Unconditionally verify active, source, and canonical .usda directories so
    // any mutation overrides Valid and Unsupported alike while preserving the
    // primary failure or unsupported reason.
    reconcile_digest_checks(ctx, record)
}

fn median_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

fn median_u64(values: &[u64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid] as f64)
    } else {
        Some(((i128::from(sorted[mid - 1]) + i128::from(sorted[mid])) as f64) / 2.0)
    }
}

fn median_i64(values: &[i64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid] as f64)
    } else {
        Some(((i128::from(sorted[mid - 1]) + i128::from(sorted[mid])) as f64) / 2.0)
    }
}

fn summarize_scalars(values: &[f64]) -> Option<ScalarSummary> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = median_f64(&sorted)?;
    Some(ScalarSummary {
        min: sorted[0],
        median,
        max: sorted[sorted.len() - 1],
        sample_count: sorted.len(),
    })
}

fn paired_open_composite_summary(pairs: &[(Option<f64>, Option<f64>)]) -> Option<ScalarSummary> {
    let composites: Vec<f64> = pairs
        .iter()
        .filter_map(|(isolated, open)| match (isolated, open) {
            (Some(iso), Some(st)) => Some(iso + st),
            _ => None,
        })
        .collect();
    summarize_scalars(&composites)
}

fn summarize_metric<'a>(
    outcomes: impl Iterator<Item = Option<&'a PhaseOutcome>>,
) -> Option<MetricSummary> {
    let mut durations = Vec::new();
    let mut peak_deltas = Vec::new();
    let mut retained_deltas = Vec::new();
    for outcome in outcomes.flatten() {
        let Some(entry) = outcome.as_measured() else {
            continue;
        };
        durations.push(entry.duration_ms);
        peak_deltas.push(entry.peak_heap_delta_bytes);
        retained_deltas.push(entry.retained_heap_delta_bytes);
    }
    if durations.is_empty() {
        return None;
    }
    durations.sort_by(f64::total_cmp);
    Some(MetricSummary {
        valid_count: durations.len(),
        min_ms: durations[0],
        median_ms: median_f64(&durations)?,
        max_ms: durations[durations.len() - 1],
        median_peak_heap_delta_bytes: median_u64(&peak_deltas)?,
        median_retained_heap_delta_bytes: median_i64(&retained_deltas)?,
    })
}

fn build_summaries(samples: &[SampleRecord]) -> Vec<BucketSummary> {
    let mut buckets: BTreeMap<
        (String, SourceFormatVariant, LoadPolicyMode, CacheState),
        Vec<&SampleRecord>,
    > = BTreeMap::new();
    for sample in samples {
        buckets
            .entry((
                sample.fixture.clone(),
                sample.variant,
                sample.load_policy,
                sample.cache_state,
            ))
            .or_default()
            .push(sample);
    }

    let mut summaries = Vec::with_capacity(buckets.len());
    for ((fixture, variant, load_policy, cache_state), group) in buckets {
        let valid: Vec<&&SampleRecord> = group
            .iter()
            .filter(|sample| matches!(sample.status, SampleStatus::Valid))
            .collect();
        let unsupported_count = group
            .iter()
            .filter(|sample| matches!(sample.status, SampleStatus::Unsupported { .. }))
            .count();
        let invalid_count = group
            .iter()
            .filter(|sample| matches!(sample.status, SampleStatus::Invalid { .. }))
            .count();
        let first = group[0];

        let disk_footprint_ratio = (first.source_total_bytes > 0)
            .then(|| first.usdc_total_bytes as f64 / first.source_total_bytes as f64);

        let paired_open_inputs: Vec<(Option<f64>, Option<f64>)> = valid
            .iter()
            .map(|sample| {
                let iso = sample
                    .isolated_layer_open
                    .as_ref()
                    .and_then(PhaseOutcome::as_measured)
                    .map(|m| m.duration_ms);
                let open = sample
                    .stage_open
                    .as_ref()
                    .and_then(PhaseOutcome::as_measured)
                    .map(|m| m.duration_ms);
                (iso, open)
            })
            .collect();
        let paired_open_composite_diagnostic_ms =
            paired_open_composite_summary(&paired_open_inputs);

        let bounded_peaks: Vec<f64> = valid
            .iter()
            .filter_map(|sample| sample.bounded_open_peak_heap_bytes.map(|v| v as f64))
            .collect();
        let bounded_open_peak_heap_bytes = summarize_scalars(&bounded_peaks);

        let save_regen_ratios: Vec<f64> = valid
            .iter()
            .filter_map(|sample| {
                let save_ms = sample
                    .save_usda
                    .as_ref()
                    .and_then(PhaseOutcome::as_measured)
                    .map(|m| m.duration_ms)?;
                let regen_ms = sample
                    .regen_usdc
                    .as_ref()
                    .and_then(PhaseOutcome::as_measured)
                    .map(|m| m.duration_ms)?;
                (save_ms > 0.0).then(|| regen_ms / save_ms)
            })
            .collect();
        let save_regen_within_sample_ratio_median = median_f64(&save_regen_ratios);
        let save_usda = summarize_metric(valid.iter().map(|s| s.save_usda.as_ref()));
        let regen_usdc = summarize_metric(valid.iter().map(|s| s.regen_usdc.as_ref()));
        let save_regen_ratio_of_medians = match (&save_usda, &regen_usdc) {
            (Some(save), Some(regen)) if save.median_ms > 0.0 => {
                Some(regen.median_ms / save.median_ms)
            }
            _ => None,
        };

        summaries.push(BucketSummary {
            fixture,
            variant,
            load_policy,
            cache_state,
            total_samples: group.len(),
            valid_count: valid.len(),
            unsupported_count,
            invalid_count,
            sealed_mmap_active_samples: valid
                .iter()
                .filter(|sample| sample.sealed_mmap_active)
                .count(),
            source_total_bytes: first.source_total_bytes,
            usdc_total_bytes: first.usdc_total_bytes,
            disk_footprint_ratio,
            paired_open_composite_diagnostic_ms,
            bounded_open_peak_heap_bytes,
            save_regen_within_sample_ratio_median,
            save_regen_ratio_of_medians,
            source_capture: summarize_metric(valid.iter().map(|s| s.source_capture.as_ref())),
            stage_open: summarize_metric(valid.iter().map(|s| s.stage_open.as_ref())),
            source_proof_fingerprint: summarize_metric(
                valid.iter().map(|s| s.source_proof_fingerprint.as_ref()),
            ),
            isolated_layer_open: summarize_metric(
                valid.iter().map(|s| s.isolated_layer_open.as_ref()),
            ),
            traversal_and_types: summarize_metric(
                valid.iter().map(|s| s.traversal_and_types.as_ref()),
            ),
            selective_bim_read: summarize_metric(
                valid.iter().map(|s| s.selective_bim_read.as_ref()),
            ),
            full_geometry_arrays: summarize_metric(
                valid.iter().map(|s| s.full_geometry_arrays.as_ref()),
            ),
            headless_projection_unseeded_proxy: summarize_metric(
                valid
                    .iter()
                    .map(|s| s.headless_projection_unseeded_proxy.as_ref()),
            ),
            headless_projection_seed_setup_proxy: summarize_metric(
                valid
                    .iter()
                    .map(|s| s.headless_projection_seed_setup_proxy.as_ref()),
            ),
            headless_projection_seeded_proxy: summarize_metric(
                valid
                    .iter()
                    .map(|s| s.headless_projection_seeded_proxy.as_ref()),
            ),
            canonical_readiness_proxy: summarize_metric(
                valid.iter().map(|s| s.canonical_readiness_proxy.as_ref()),
            ),
            save_usda,
            regen_usdc,
        });
    }
    summaries
}

fn fmt_metric(metric: &Option<MetricSummary>) -> String {
    match metric {
        Some(summary) => format!("{:.3}", summary.median_ms),
        None => "n/a".to_owned(),
    }
}

fn fmt_scalar(scalar: &Option<ScalarSummary>) -> String {
    match scalar {
        Some(summary) => format!("{:.3}", summary.median),
        None => "n/a".to_owned(),
    }
}

fn print_summary_table(fixture: &str, summaries: &[BucketSummary]) {
    println!(
        "\n=== source_format_baseline: {fixture} (medians in ms; mem={MEMORY_METHOD_NOTE}) ==="
    );
    println!(
        "{:<18} {:<10} {:<6} {:<6} {:>11} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "variant",
        "load",
        "cache",
        "mmap",
        "v/u/i",
        "capture",
        "open",
        "layer",
        "paired",
        "trav",
        "bim",
        "geom",
        "proj_u",
        "proj_s",
        "save_a",
    );
    for row in summaries.iter().filter(|row| row.fixture == fixture) {
        let mmap = if row.sealed_mmap_active_samples > 0 {
            format!("{}/{}", row.sealed_mmap_active_samples, row.valid_count)
        } else {
            "off".to_owned()
        };
        let counts = format!(
            "{}/{}/{}",
            row.valid_count, row.unsupported_count, row.invalid_count
        );
        println!(
            "{:<18} {:<10} {:<6} {:<6} {:>11} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
            row.variant.as_str(),
            row.load_policy.as_str(),
            row.cache_state.as_str(),
            mmap,
            counts,
            fmt_metric(&row.source_capture),
            fmt_metric(&row.stage_open),
            fmt_metric(&row.isolated_layer_open),
            fmt_scalar(&row.paired_open_composite_diagnostic_ms),
            fmt_metric(&row.traversal_and_types),
            fmt_metric(&row.selective_bim_read),
            fmt_metric(&row.full_geometry_arrays),
            fmt_metric(&row.headless_projection_unseeded_proxy),
            fmt_metric(&row.headless_projection_seeded_proxy),
            fmt_metric(&row.save_usda),
        );
    }
}

/// Persists `report` via temp-file creation in the target directory followed by
/// atomic rename. Prevents partial or truncated writes, and does not claim
/// power-loss `fsync` durability.
fn write_report_atomic(path: &Path, report: &BaselineReport) -> Result<()> {
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)
        .with_context(|| format!("create report parent directory {}", parent.display()))?;
    let payload = serde_json::to_vec_pretty(report).context("serialize baseline report")?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("create temp report file in {}", parent.display()))?;
    temp.write_all(&payload)
        .context("write temp baseline report payload")?;
    temp.flush().context("flush temp baseline report")?;
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("atomically persist baseline report to {}", path.display()))?;
    Ok(())
}

fn configured_output_path() -> Option<PathBuf> {
    let raw = std::env::var(OUT_ENV).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn compute_report_decision_eligible(
    expected_fixtures: &[String],
    fixture_outcomes: &BTreeMap<String, FixtureOutcome>,
) -> bool {
    if expected_fixtures.is_empty() {
        return false;
    }
    let all_expected_eligible = expected_fixtures.iter().all(|name| {
        fixture_outcomes
            .get(name)
            .is_some_and(FixtureOutcome::is_decision_eligible)
    });
    let no_ineligible_recorded = fixture_outcomes
        .values()
        .all(FixtureOutcome::is_decision_eligible);
    all_expected_eligible && no_ineligible_recorded
}

fn merge_expected_fixtures(target: &mut Vec<String>, incoming: &[String]) {
    for name in incoming {
        if !target.iter().any(|existing| existing == name) {
            target.push(name.clone());
        }
    }
}

fn publish_fixture_outcome_with_lock(
    state_lock: &Mutex<SharedReportState>,
    output_path: Option<&Path>,
    expected_fixtures: &[String],
    environment: EnvironmentInfo,
    outcome: FixtureOutcome,
    new_samples: Vec<SampleRecord>,
) -> Result<BaselineReport> {
    let fixture = outcome.fixture_name().to_owned();
    let mut state = state_lock.lock().map_err(|_| {
        anyhow!(
            "report state mutex poisoned; refusing to read or mutate shared report — start a fresh exclusive run"
        )
    })?;
    merge_expected_fixtures(&mut state.expected_fixtures, expected_fixtures);
    state.fixture_outcomes.insert(fixture.clone(), outcome);
    state.samples.extend(new_samples);
    let summaries = build_summaries(&state.samples);
    print_summary_table(&fixture, &summaries);
    let decision_eligible =
        compute_report_decision_eligible(&state.expected_fixtures, &state.fixture_outcomes);
    let report = BaselineReport {
        schema: REPORT_SCHEMA,
        run_id: state.run_id.clone(),
        expected_fixtures: state.expected_fixtures.clone(),
        decision_eligible,
        environment,
        fixture_outcomes: state.fixture_outcomes.clone(),
        samples: state.samples.clone(),
        summaries,
    };
    if let Some(path) = output_path {
        write_report_atomic(path, &report)?;
    }
    Ok(report)
}

fn persist_standalone_report(
    path: &Path,
    fixture_meta: FixtureMetadata,
    samples: Vec<SampleRecord>,
    repetitions: usize,
) -> Result<()> {
    let fixture_name = fixture_meta.fixture.clone();
    let expected_fixtures = vec![fixture_name.clone()];
    let invalid_reasons: Vec<String> = samples
        .iter()
        .filter_map(|sample| match &sample.status {
            SampleStatus::Invalid { reason } => Some(format!(
                "{}/{}/{}/{} rep {}: {reason}",
                sample.fixture,
                sample.variant.as_str(),
                sample.load_policy.as_str(),
                sample.cache_state.as_str(),
                sample.repetition
            )),
            SampleStatus::Valid | SampleStatus::Unsupported { .. } => None,
        })
        .collect();
    let (matrix_status, fixture_eligible) = if invalid_reasons.is_empty() {
        (MatrixStatus::Passed, true)
    } else {
        (
            MatrixStatus::Failed {
                reasons: invalid_reasons,
            },
            false,
        )
    };
    let mut fixture_outcomes = BTreeMap::new();
    fixture_outcomes.insert(
        fixture_name,
        FixtureOutcome::Qualified {
            metadata: fixture_meta,
            matrix_status,
            decision_eligible: fixture_eligible,
        },
    );
    let summaries = build_summaries(&samples);
    let decision_eligible = compute_report_decision_eligible(&expected_fixtures, &fixture_outcomes);
    let report = BaselineReport {
        schema: REPORT_SCHEMA,
        run_id: next_run_id(),
        expected_fixtures,
        decision_eligible,
        environment: environment_info(repetitions),
        fixture_outcomes,
        samples,
        summaries,
    };
    write_report_atomic(path, &report)
}

fn publish_qualification_failure(
    report_lock: &Mutex<SharedReportState>,
    output_path: Option<&Path>,
    expected_fixture_names: &[String],
    environment: EnvironmentInfo,
    kind: FixtureKind,
    stage: &str,
    primary_err: anyhow::Error,
) -> anyhow::Error {
    let outcome = FixtureOutcome::QualificationFailed {
        fixture: kind.as_str().to_owned(),
        stage: stage.to_owned(),
        reason: format!("{primary_err:#}"),
    };
    match publish_fixture_outcome_with_lock(
        report_lock,
        output_path,
        expected_fixture_names,
        environment,
        outcome,
        Vec::new(),
    ) {
        Ok(_) => primary_err,
        Err(publish_err) => anyhow!(
            "{stage} failed ({primary_err:#}); additionally failed to persist structured qualification failure report ({publish_err:#})"
        ),
    }
}

fn prepare_cold_copy(source_dir: &Path) -> Result<TempDir> {
    let dir = TempDir::new().context("create cold fixture copy directory")?;
    copy_dir_recursive(source_dir, dir.path()).context("copy source fixture directory")?;
    Ok(dir)
}

fn run_fixture_entry<F>(
    kind: FixtureKind,
    repetitions: usize,
    explicit_output_path: Option<&Path>,
    report_lock: &Mutex<SharedReportState>,
    expected_fixtures: &[FixtureKind],
    fault: MatrixFaultInjection,
    fixture_builder: F,
) -> Result<BaselineReport>
where
    F: FnOnce(FixtureKind) -> Result<QualifiedFixturePair>,
{
    let resolved_output_path = resolve_output_path(explicit_output_path)?;
    let environment = environment_info(repetitions);
    let expected_fixture_names: Vec<String> = expected_fixtures
        .iter()
        .map(|fixture| fixture.as_str().to_owned())
        .collect();

    let pair = match fixture_builder(kind) {
        Ok(pair) => pair,
        Err(build_err) => {
            return Err(publish_qualification_failure(
                report_lock,
                resolved_output_path.as_deref(),
                &expected_fixture_names,
                environment,
                kind,
                "build_or_qualification",
                build_err,
            ));
        }
    };

    let canonical_counts = match compute_canonical_counts_by_policy(&pair.usda_root()) {
        Ok(counts) => counts,
        Err(witness_err) => {
            return Err(publish_qualification_failure(
                report_lock,
                resolved_output_path.as_deref(),
                &expected_fixture_names,
                environment,
                kind,
                "canonical_count_witness",
                witness_err,
            ));
        }
    };

    run_matrix_for_fixture(
        &pair,
        repetitions,
        resolved_output_path.as_deref(),
        report_lock,
        &expected_fixture_names,
        environment,
        canonical_counts,
        fault,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_matrix_for_fixture(
    pair: &QualifiedFixturePair,
    repetitions: usize,
    output_path: Option<&Path>,
    report_lock: &Mutex<SharedReportState>,
    expected_fixture_names: &[String],
    environment: EnvironmentInfo,
    canonical_counts: CanonicalCountsByPolicy,
    fault_injection: MatrixFaultInjection,
) -> Result<BaselineReport> {
    let metadata = build_fixture_metadata(pair);
    let canonical_usda_root = pair.usda_root();
    let mut expected_keys = Vec::new();
    let mut samples = Vec::new();

    for load_policy in LoadPolicyMode::ALL {
        let expected_summary = match load_policy {
            LoadPolicyMode::LoadAll => &pair.report.load_all,
            LoadPolicyMode::LoadNone => &pair.report.load_none,
        };
        let expected_canonical_counts = canonical_counts.for_policy(load_policy);
        for rep in 1..=repetitions {
            let variants = SourceFormatVariant::rotated(rep);
            for (pos, variant) in variants.into_iter().enumerate() {
                for cache_state in CacheState::ALL {
                    expected_keys.push(SampleGridKey {
                        variant,
                        load_policy,
                        cache_state,
                        repetition: rep,
                    });
                }
                let format = variant.format();
                let source_dir = pair.dir_for(format);
                let root_rel = match pair.mapping.root_rel(format) {
                    Ok(rel) => rel,
                    Err(err) => {
                        for cache_state in CacheState::ALL {
                            samples.push(SampleRecord::invalid_for_identity(
                                pair.kind,
                                variant,
                                load_policy,
                                cache_state,
                                rep,
                                pos,
                                metadata.usda_total_bytes,
                                metadata.usdc_total_bytes,
                                "prepare",
                                format!("resolve root layer path: {err:#}"),
                            ));
                        }
                        continue;
                    }
                };
                let source_root = source_dir.join(root_rel);
                let expected_digests = pair.digests_for(format);

                for cache_state in CacheState::ALL {
                    if cache_state == CacheState::Warm {
                        let warm_ctx = SampleContext {
                            fixture_kind: pair.kind,
                            variant,
                            load_policy,
                            cache_state: CacheState::Warm,
                            repetition: rep,
                            variant_order_position: pos,
                            mapping: &pair.mapping,
                            canonical_usda_dir: &pair.usda_dir,
                            canonical_usda_root: &canonical_usda_root,
                            expected_canonical_digests: &pair.usda_digests,
                            source_dir,
                            expected_source_digests: expected_digests,
                            active_dir: source_dir,
                            active_root: &source_root,
                            expected_active_digests: expected_digests,
                            expected_summary,
                            expected_canonical_counts,
                            source_total_bytes: metadata.usda_total_bytes,
                            usdc_total_bytes: metadata.usdc_total_bytes,
                        };
                        let warmup = run_single_sample(&warm_ctx, MatrixFaultInjection::None);
                        match &warmup.status {
                            SampleStatus::Valid => {}
                            SampleStatus::Unsupported { reason } => {
                                samples.push(SampleRecord::unsupported(&warm_ctx, reason.clone()));
                                continue;
                            }
                            SampleStatus::Invalid { reason } => {
                                samples.push(SampleRecord::invalid(
                                    &warm_ctx,
                                    "warmup",
                                    format!("warmup failed: {reason}"),
                                ));
                                continue;
                            }
                        }
                    }

                    let cold_copy = if cache_state == CacheState::Cold {
                        if fault_injection == MatrixFaultInjection::FailPrepForVariant(variant) {
                            samples.push(SampleRecord::invalid_for_identity(
                                pair.kind,
                                variant,
                                load_policy,
                                cache_state,
                                rep,
                                pos,
                                metadata.usda_total_bytes,
                                metadata.usdc_total_bytes,
                                "prepare",
                                "simulated cold fixture copy failure",
                            ));
                            continue;
                        }
                        match prepare_cold_copy(source_dir) {
                            Ok(dir) => Some(dir),
                            Err(err) => {
                                samples.push(SampleRecord::invalid_for_identity(
                                    pair.kind,
                                    variant,
                                    load_policy,
                                    cache_state,
                                    rep,
                                    pos,
                                    metadata.usda_total_bytes,
                                    metadata.usdc_total_bytes,
                                    "prepare",
                                    format!("{err:#}"),
                                ));
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    let active_dir = cold_copy.as_ref().map_or(source_dir, TempDir::path);
                    let active_root = cold_copy
                        .as_ref()
                        .map_or_else(|| source_root.clone(), |dir| dir.path().join(root_rel));

                    if cache_state == CacheState::Cold
                        && fault_injection
                            == MatrixFaultInjection::CorruptActiveCopyBeforeOpen(variant)
                    {
                        if let Err(err) = fs::write(&active_root, b"NOT-A-VALID-USD-LAYER") {
                            samples.push(SampleRecord::invalid_for_identity(
                                pair.kind,
                                variant,
                                load_policy,
                                cache_state,
                                rep,
                                pos,
                                metadata.usda_total_bytes,
                                metadata.usdc_total_bytes,
                                "prepare",
                                format!("inject corrupt active copy: {err:#}"),
                            ));
                            continue;
                        }
                    }

                    let mut active_digests_override: Option<BTreeMap<String, FileDigest>> = None;
                    if cache_state == CacheState::Cold
                        && matches!(
                            fault_injection,
                            MatrixFaultInjection::MutateActualStageValueEqualCount {
                                variant: target_variant,
                                load_policy: target_policy,
                                cache_state: target_cache,
                                repetition: target_rep,
                            } if target_variant == variant
                                && target_policy == load_policy
                                && target_cache == cache_state
                                && target_rep == rep
                        )
                    {
                        let contents = match fs::read_to_string(&active_root) {
                            Ok(text) => text,
                            Err(err) => {
                                samples.push(SampleRecord::invalid_for_identity(
                                    pair.kind,
                                    variant,
                                    load_policy,
                                    cache_state,
                                    rep,
                                    pos,
                                    metadata.usda_total_bytes,
                                    metadata.usdc_total_bytes,
                                    "prepare",
                                    format!("read active copy for equal-count mutation: {err:#}"),
                                ));
                                continue;
                            }
                        };
                        let mutated = contents.replacen("\"North Campus\"", "\"South Campus\"", 1);
                        if mutated == contents {
                            samples.push(SampleRecord::invalid_for_identity(
                                pair.kind,
                                variant,
                                load_policy,
                                cache_state,
                                rep,
                                pos,
                                metadata.usda_total_bytes,
                                metadata.usdc_total_bytes,
                                "prepare",
                                "equal-count mutation target string not found in active copy",
                            ));
                            continue;
                        }
                        if let Err(err) = fs::write(&active_root, mutated) {
                            samples.push(SampleRecord::invalid_for_identity(
                                pair.kind,
                                variant,
                                load_policy,
                                cache_state,
                                rep,
                                pos,
                                metadata.usda_total_bytes,
                                metadata.usdc_total_bytes,
                                "prepare",
                                format!("write equal-count mutated active copy: {err:#}"),
                            ));
                            continue;
                        }
                        match collect_directory_digests(active_dir) {
                            Ok(digests) => active_digests_override = Some(digests),
                            Err(err) => {
                                samples.push(SampleRecord::invalid_for_identity(
                                    pair.kind,
                                    variant,
                                    load_policy,
                                    cache_state,
                                    rep,
                                    pos,
                                    metadata.usda_total_bytes,
                                    metadata.usdc_total_bytes,
                                    "prepare",
                                    format!("digest equal-count mutated active copy: {err:#}"),
                                ));
                                continue;
                            }
                        }
                    }

                    let expected_active_digests =
                        active_digests_override.as_ref().unwrap_or(expected_digests);
                    let ctx = SampleContext {
                        fixture_kind: pair.kind,
                        variant,
                        load_policy,
                        cache_state,
                        repetition: rep,
                        variant_order_position: pos,
                        mapping: &pair.mapping,
                        canonical_usda_dir: &pair.usda_dir,
                        canonical_usda_root: &canonical_usda_root,
                        expected_canonical_digests: &pair.usda_digests,
                        source_dir,
                        expected_source_digests: expected_digests,
                        active_dir,
                        active_root: &active_root,
                        expected_active_digests,
                        expected_summary,
                        expected_canonical_counts,
                        source_total_bytes: metadata.usda_total_bytes,
                        usdc_total_bytes: metadata.usdc_total_bytes,
                    };
                    let mut sample = run_single_sample(&ctx, fault_injection);
                    if matches!(
                        fault_injection,
                        MatrixFaultInjection::PerturbRecordedNormalCount {
                            variant: target_variant,
                            load_policy: target_policy,
                            cache_state: target_cache,
                            repetition: target_rep,
                        } if target_variant == variant
                            && target_policy == load_policy
                            && target_cache == cache_state
                            && target_rep == rep
                    ) && let Some(ref mut counts) = sample.semantic
                    {
                        counts.normal_count = counts.normal_count.saturating_add(1);
                    }
                    samples.push(sample);
                }
            }
        }
    }

    // Reconcile every row against the independent canonical witness and planned
    // matrix grid BEFORE summaries and durable report publication so no failed
    // or mismatched row can enter valid counts or medians.
    let matrix_outcome =
        reconcile_matrix_requirements_in_place(&mut samples, &expected_keys, &canonical_counts);
    let outcome = FixtureOutcome::Qualified {
        metadata,
        matrix_status: matrix_outcome.status.clone(),
        decision_eligible: matrix_outcome.decision_eligible,
    };
    let report = publish_fixture_outcome_with_lock(
        report_lock,
        output_path,
        expected_fixture_names,
        environment,
        outcome,
        samples,
    )?;
    if !matrix_outcome.decision_eligible {
        let reasons = match matrix_outcome.status {
            MatrixStatus::Failed { reasons } => reasons.join("; "),
            MatrixStatus::Passed => "matrix marked ineligible without explicit reason".to_owned(),
        };
        return Err(anyhow!("matrix qualification failed: {reasons}"));
    }
    Ok(report)
}

fn reconcile_matrix_requirements_in_place(
    samples: &mut [SampleRecord],
    expected_keys: &[SampleGridKey],
    canonical_counts: &CanonicalCountsByPolicy,
) -> MatrixOutcome {
    let mut failure_reasons = Vec::new();
    let mut seen_counts: BTreeMap<SampleGridKey, usize> = BTreeMap::new();

    for sample in samples.iter_mut() {
        let key = SampleGridKey {
            variant: sample.variant,
            load_policy: sample.load_policy,
            cache_state: sample.cache_state,
            repetition: sample.repetition,
        };
        *seen_counts.entry(key).or_insert(0) += 1;
        let row_label = format!(
            "{}/{}/{}/{} rep {}",
            sample.fixture,
            sample.variant.as_str(),
            sample.load_policy.as_str(),
            sample.cache_state.as_str(),
            sample.repetition
        );
        let expected_for_policy = canonical_counts.for_policy(sample.load_policy);

        match &sample.status {
            SampleStatus::Valid => {
                let mut row_error = None;
                match sample.semantic {
                    None => {
                        row_error = Some(format!(
                            "reconciliation: {row_label}: valid sample missing semantic counts"
                        ));
                    }
                    Some(actual_counts) => {
                        if let Err(err) = check_semantic_counts_equal(
                            &row_label,
                            expected_for_policy,
                            actual_counts,
                        ) {
                            row_error = Some(format!("reconciliation: {err}"));
                        }
                    }
                }
                if row_error.is_none()
                    && (sample.unseeded_projected_entities.is_none()
                        || sample.unseeded_projected_entities != sample.seeded_projected_entities)
                {
                    row_error = Some(format!(
                        "reconciliation: {row_label}: projected entity mismatch: unseeded={:?}, seeded={:?}",
                        sample.unseeded_projected_entities, sample.seeded_projected_entities
                    ));
                }
                if row_error.is_none()
                    && sample.seeded_mesh_count != Some(expected_for_policy.mesh_count)
                {
                    row_error = Some(format!(
                        "reconciliation: {row_label}: seeded mesh count mismatch: {:?} != {}",
                        sample.seeded_mesh_count, expected_for_policy.mesh_count
                    ));
                }
                if let Some(reason) = row_error {
                    sample.status = SampleStatus::Invalid { reason };
                }
            }
            SampleStatus::Unsupported { reason } => {
                if reason.is_empty() {
                    sample.status = SampleStatus::Invalid {
                        reason: format!(
                            "reconciliation: {row_label}: unsupported sample must record non-empty reason"
                        ),
                    };
                } else if matches!(
                    sample.variant,
                    SourceFormatVariant::UsdaOwned | SourceFormatVariant::UsdcOwned
                ) {
                    sample.status = SampleStatus::Invalid {
                        reason: format!(
                            "unexpected unsupported required baseline variant: {row_label}: {reason}"
                        ),
                    };
                }
            }
            SampleStatus::Invalid { .. } => {}
        }
    }

    for expected_key in expected_keys {
        match seen_counts.get(expected_key).copied().unwrap_or(0) {
            0 => failure_reasons.push(format!(
                "missing planned sample key {}/{}/{} rep {}",
                expected_key.variant.as_str(),
                expected_key.load_policy.as_str(),
                expected_key.cache_state.as_str(),
                expected_key.repetition
            )),
            1 => {}
            count => failure_reasons.push(format!(
                "duplicate sample key {}/{}/{} rep {} (count={count})",
                expected_key.variant.as_str(),
                expected_key.load_policy.as_str(),
                expected_key.cache_state.as_str(),
                expected_key.repetition
            )),
        }
    }

    if canonical_counts.load_all.prim_count <= canonical_counts.load_none.prim_count {
        failure_reasons.push(format!(
            "canonical LoadAll prim_count ({}) must exceed LoadNone prim_count ({})",
            canonical_counts.load_all.prim_count, canonical_counts.load_none.prim_count
        ));
    }
    if canonical_counts.load_all.vertex_count <= canonical_counts.load_none.vertex_count {
        failure_reasons.push(format!(
            "canonical LoadAll vertex_count ({}) must exceed LoadNone vertex_count ({})",
            canonical_counts.load_all.vertex_count, canonical_counts.load_none.vertex_count
        ));
    }

    for variant in [
        SourceFormatVariant::UsdaOwned,
        SourceFormatVariant::UsdcOwned,
    ] {
        for load_policy in LoadPolicyMode::ALL {
            for cache_state in CacheState::ALL {
                let bucket_rows: Vec<&SampleRecord> = samples
                    .iter()
                    .filter(|s| {
                        s.variant == variant
                            && s.load_policy == load_policy
                            && s.cache_state == cache_state
                    })
                    .collect();
                let valid_count = bucket_rows
                    .iter()
                    .filter(|s| matches!(s.status, SampleStatus::Valid))
                    .count();
                let invalid_count = bucket_rows
                    .iter()
                    .filter(|s| matches!(s.status, SampleStatus::Invalid { .. }))
                    .count();
                if invalid_count > 0 {
                    failure_reasons.push(format!(
                        "required baseline bucket {}/{}/{} contains {invalid_count} invalid sample(s)",
                        variant.as_str(),
                        load_policy.as_str(),
                        cache_state.as_str()
                    ));
                }
                if valid_count == 0 {
                    failure_reasons.push(format!(
                        "required baseline bucket {}/{}/{} has zero valid samples",
                        variant.as_str(),
                        load_policy.as_str(),
                        cache_state.as_str()
                    ));
                }
            }
        }
    }

    for sample in samples.iter() {
        if let SampleStatus::Invalid { reason } = &sample.status {
            failure_reasons.push(format!(
                "invalid sample {}/{}/{}/{} rep {}: {reason}",
                sample.fixture,
                sample.variant.as_str(),
                sample.load_policy.as_str(),
                sample.cache_state.as_str(),
                sample.repetition
            ));
        }
    }

    if failure_reasons.is_empty() {
        MatrixOutcome {
            status: MatrixStatus::Passed,
            decision_eligible: true,
        }
    } else {
        MatrixOutcome {
            status: MatrixStatus::Failed {
                reasons: failure_reasons,
            },
            decision_eligible: false,
        }
    }
}

fn run_fixture_matrix(kind: FixtureKind) {
    let _guard = MEASUREMENT_LOCK
        .lock()
        .expect("measurement mutex poisoned; start a fresh exclusive run");
    let repetitions = configured_repetitions();
    let state_lock = REPORT_STATE.get_or_init(|| Mutex::new(SharedReportState::default()));
    run_fixture_entry(
        kind,
        repetitions,
        None,
        state_lock,
        &[FixtureKind::SmallComposed, FixtureKind::GeometryHeavy],
        MatrixFaultInjection::None,
        build_and_qualify_fixture,
    )
    .expect("baseline matrix run must succeed after durable report publication");
}

#[test]
#[ignore = "controlled benchmark matrix; run explicitly with --ignored"]
fn profiles_small_composed_usda_versus_usdc_baseline() {
    run_fixture_matrix(FixtureKind::SmallComposed);
}

#[test]
#[ignore = "controlled benchmark matrix; run explicitly with --ignored"]
fn profiles_geometry_heavy_usda_versus_usdc_baseline() {
    run_fixture_matrix(FixtureKind::GeometryHeavy);
}

#[test]
fn corrupt_source_records_invalid_sample_and_preserves_usda_fallback() {
    let _guard = MEASUREMENT_LOCK
        .lock()
        .expect("measurement mutex poisoned; start a fresh exclusive run");
    let pair = build_and_qualify_fixture(FixtureKind::SmallComposed)
        .expect("build and qualify small composed fixture");
    let metadata = build_fixture_metadata(&pair);
    let canonical_usda_root = pair.usda_root();

    let corrupt_dir = TempDir::new().expect("create corrupt fixture temp dir");
    copy_dir_recursive(&pair.usdc_dir, corrupt_dir.path()).expect("copy usdc fixture");
    let corrupt_root = corrupt_dir.path().join("root.usdc");
    fs::write(&corrupt_root, b"NOT-A-VALID-USDC-FILE").expect("corrupt root.usdc copy");
    let corrupt_digests =
        collect_directory_digests(corrupt_dir.path()).expect("digest corrupt fixture copy");

    let canonical_counts = compute_canonical_counts_by_policy(&canonical_usda_root)
        .expect("compute canonical semantic counts");

    let corrupt_ctx = SampleContext {
        fixture_kind: pair.kind,
        variant: SourceFormatVariant::UsdcOwned,
        load_policy: LoadPolicyMode::LoadAll,
        cache_state: CacheState::Cold,
        repetition: 1,
        variant_order_position: 0,
        mapping: &pair.mapping,
        canonical_usda_dir: &pair.usda_dir,
        canonical_usda_root: &canonical_usda_root,
        expected_canonical_digests: &pair.usda_digests,
        source_dir: corrupt_dir.path(),
        expected_source_digests: &corrupt_digests,
        active_dir: corrupt_dir.path(),
        active_root: &corrupt_root,
        expected_active_digests: &corrupt_digests,
        expected_summary: &pair.report.load_all,
        expected_canonical_counts: canonical_counts.load_all,
        source_total_bytes: metadata.usda_total_bytes,
        usdc_total_bytes: metadata.usdc_total_bytes,
    };
    let invalid = run_single_sample(&corrupt_ctx, MatrixFaultInjection::None);

    let fallback_ctx = SampleContext {
        fixture_kind: pair.kind,
        variant: SourceFormatVariant::UsdaOwned,
        load_policy: LoadPolicyMode::LoadAll,
        cache_state: CacheState::Cold,
        repetition: 1,
        variant_order_position: 1,
        mapping: &pair.mapping,
        canonical_usda_dir: &pair.usda_dir,
        canonical_usda_root: &canonical_usda_root,
        expected_canonical_digests: &pair.usda_digests,
        source_dir: &pair.usda_dir,
        expected_source_digests: &pair.usda_digests,
        active_dir: &pair.usda_dir,
        active_root: &canonical_usda_root,
        expected_active_digests: &pair.usda_digests,
        expected_summary: &pair.report.load_all,
        expected_canonical_counts: canonical_counts.load_all,
        source_total_bytes: metadata.usda_total_bytes,
        usdc_total_bytes: metadata.usdc_total_bytes,
    };
    let fallback = run_single_sample(&fallback_ctx, MatrixFaultInjection::None);

    let report_dir = TempDir::new().expect("create report temp dir");
    let report_path = report_dir.path().join("corrupt_report.json");
    persist_standalone_report(
        &report_path,
        metadata,
        vec![invalid.clone(), fallback.clone()],
        1,
    )
    .expect("persist corrupt source report");

    let persisted: serde_json::Value =
        serde_json::from_slice(&fs::read(&report_path).expect("read persisted JSON report"))
            .expect("parse persisted JSON report");
    assert_eq!(persisted["schema"], REPORT_SCHEMA);
    assert_eq!(persisted["decision_eligible"], false);
    assert_eq!(
        persisted["fixture_outcomes"]["small_composed"]["outcome"],
        "qualified"
    );
    assert_eq!(
        persisted["fixture_outcomes"]["small_composed"]["decision_eligible"],
        false
    );
    let persisted_samples = persisted["samples"].as_array().expect("samples array");
    let corrupt_entry = persisted_samples
        .iter()
        .find(|entry| entry["variant"] == "usdc_owned")
        .expect("corrupt sample persisted");
    assert_eq!(corrupt_entry["status"]["state"], "invalid");
    let reason = corrupt_entry["status"]["reason"]
        .as_str()
        .expect("invalid reason string");
    assert!(!reason.is_empty(), "invalid reason must be non-empty");
    assert!(invalid.stage_open.is_none());
    assert!(invalid.isolated_layer_open.is_none());
    assert!(invalid.semantic.is_none());

    let summaries = persisted["summaries"].as_array().expect("summaries array");
    let corrupt_summary = summaries
        .iter()
        .find(|entry| entry["variant"] == "usdc_owned")
        .expect("corrupt bucket summary");
    assert_eq!(corrupt_summary["valid_count"], 0);
    assert_eq!(corrupt_summary["invalid_count"], 1);
    assert!(corrupt_summary["stage_open"].is_null());

    let fallback_summary = summaries
        .iter()
        .find(|entry| entry["variant"] == "usda_owned")
        .expect("fallback bucket summary");
    assert_eq!(fallback_summary["valid_count"], 1);
    assert_eq!(fallback_summary["invalid_count"], 0);
    assert!(matches!(fallback.status, SampleStatus::Valid));

    verify_directory_digests(&pair.usda_dir, &pair.usda_digests)
        .expect("canonical .usda fixture remains unmodified");
}

#[test]
fn mid_matrix_failure_and_active_copy_mutation_persist_invalid_records() {
    let _guard = MEASUREMENT_LOCK
        .lock()
        .expect("measurement mutex poisoned; start a fresh exclusive run");
    let pair = build_and_qualify_fixture(FixtureKind::SmallComposed)
        .expect("build and qualify small composed fixture");
    let canonical_counts = compute_canonical_counts_by_policy(&pair.usda_root())
        .expect("compute canonical semantic counts");
    let expected_fixture_names = vec![FixtureKind::SmallComposed.as_str().to_owned()];

    let cases = [
        (
            "prep_failure.json",
            MatrixFaultInjection::FailPrepForVariant(SourceFormatVariant::UsdaOwned),
            "usda_owned",
            "prepare:",
        ),
        (
            "mutate_after_open.json",
            MatrixFaultInjection::MutateActiveCopyAfterOpen(SourceFormatVariant::UsdaOwned),
            "usda_owned",
            "mutated",
        ),
        (
            "corrupt_before_open.json",
            MatrixFaultInjection::CorruptActiveCopyBeforeOpen(SourceFormatVariant::UsdaOwned),
            "usda_owned",
            "mutated",
        ),
    ];

    for (filename, fault, failed_variant, expected_substring) in cases {
        let report_dir = TempDir::new().expect("create report temp dir");
        let report_path = report_dir.path().join(filename);
        let isolated_lock = Mutex::new(SharedReportState::default());

        let result = run_matrix_for_fixture(
            &pair,
            1,
            Some(&report_path),
            &isolated_lock,
            &expected_fixture_names,
            environment_info(1),
            canonical_counts,
            fault,
        );
        assert!(
            result.is_err(),
            "expected matrix runner to return Err for {filename} after durable publication"
        );

        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(&report_path).expect("read persisted report"))
                .expect("parse persisted JSON report");
        assert_eq!(persisted["schema"], REPORT_SCHEMA);
        assert_eq!(persisted["decision_eligible"], false);
        assert_eq!(
            persisted["fixture_outcomes"]["small_composed"]["matrix_status"]["status"],
            "failed"
        );
        assert_eq!(
            persisted["fixture_outcomes"]["small_composed"]["decision_eligible"],
            false
        );
        let persisted_samples = persisted["samples"].as_array().expect("samples array");
        assert!(
            persisted_samples.iter().any(|entry| {
                entry["variant"] == "usdc_owned"
                    && entry["load_policy"] == "load_all"
                    && entry["status"]["state"] == "valid"
            }),
            "{filename}: earlier valid usdc_owned samples must be persisted alongside failure"
        );

        let failed_sample = persisted_samples
            .iter()
            .find(|entry| {
                entry["variant"] == failed_variant
                    && entry["load_policy"] == "load_all"
                    && entry["cache_state"] == "cold"
            })
            .expect("failed cold sample persisted");
        assert_eq!(failed_sample["status"]["state"], "invalid");
        let reason = failed_sample["status"]["reason"]
            .as_str()
            .expect("invalid reason string");
        assert!(
            reason.contains(expected_substring),
            "{filename}: expected reason containing {expected_substring:?}, got: {reason}"
        );

        let summaries = persisted["summaries"].as_array().expect("summaries array");
        let failed_summary = summaries
            .iter()
            .find(|entry| {
                entry["variant"] == failed_variant
                    && entry["load_policy"] == "load_all"
                    && entry["cache_state"] == "cold"
            })
            .expect("failed bucket summary persisted");
        assert_eq!(failed_summary["valid_count"], 0);
        assert_eq!(failed_summary["invalid_count"], 1);
        assert!(failed_summary["stage_open"].is_null());
        assert!(failed_summary["paired_open_composite_diagnostic_ms"].is_null());
        assert!(failed_summary["bounded_open_peak_heap_bytes"].is_null());
    }
}

#[test]
fn poisoned_report_lock_fails_closed_without_mutating_artifact() {
    let report_dir = TempDir::new().expect("create sentinel report dir");
    let sentinel_path = report_dir.path().join("sentinel_report.json");
    let sentinel_bytes = br#"{"sentinel":"unchanged"}"#.to_vec();
    fs::write(&sentinel_path, &sentinel_bytes).expect("write sentinel file");

    let poisoned_lock = std::sync::Arc::new(Mutex::new(SharedReportState::default()));
    let worker_lock = std::sync::Arc::clone(&poisoned_lock);
    let handle = std::thread::spawn(move || {
        let _guard = worker_lock.lock().expect("lock mutex to poison");
        panic!("intentional poison");
    });
    assert!(handle.join().is_err(), "helper thread must panic to poison");

    let meta = FixtureMetadata {
        fixture: "small_composed".to_owned(),
        qualified_load_all_prims: 0,
        qualified_load_none_prims: 0,
        usda_total_bytes: 0,
        usdc_total_bytes: 0,
        usda_files: Vec::new(),
        usdc_files: Vec::new(),
    };
    let outcome = FixtureOutcome::Qualified {
        metadata: meta,
        matrix_status: MatrixStatus::Passed,
        decision_eligible: true,
    };
    let err = publish_fixture_outcome_with_lock(
        &poisoned_lock,
        Some(&sentinel_path),
        &["small_composed".to_owned()],
        environment_info(1),
        outcome,
        Vec::new(),
    )
    .expect_err("poisoned report lock must fail closed");
    assert!(
        err.to_string().contains("poison"),
        "expected poison diagnostic in error, got: {err}"
    );
    let after_bytes = fs::read(&sentinel_path).expect("read sentinel file after failed publish");
    assert_eq!(
        after_bytes, sentinel_bytes,
        "poisoned report publish must not mutate pre-existing artifact"
    );
}

#[test]
fn missing_required_mesh_seed_fails_seeded_projection() {
    let pair = build_and_qualify_fixture(FixtureKind::SmallComposed)
        .expect("build and qualify small composed fixture");
    let stage = open_stage(&pair.usda_root(), InitialLoadSet::LoadAll).expect("open fixture stage");
    let missing_path = openusd::sdf::Path::new("/World/DoesNotExistMesh")
        .expect("construct nonexistent mesh prim path");
    let mut seed = ProjectionSeed::default();
    let mut meshes = Assets::<Mesh>::default();

    let err = populate_required_mesh_seeds(&stage, &[missing_path], &mut seed, &mut meshes)
        .expect_err("missing required mesh must fail seeded projection setup");
    assert!(
        err.to_string().contains("DoesNotExistMesh"),
        "expected missing mesh path in error, got: {err}"
    );
}

#[test]
fn summary_median_and_paired_composite_arithmetic_handles_odd_even_and_signed() {
    assert_eq!(median_u64(&[10, 30, 50]), Some(30.0));
    assert_eq!(median_u64(&[10, 90]), Some(50.0));
    assert_eq!(median_i64(&[-9, 1]), Some(-4.0));
    assert_eq!(median_f64(&[]), None);
    assert_eq!(median_u64(&[]), None);
    assert_eq!(median_i64(&[]), None);

    let paired = paired_open_composite_summary(&[
        (Some(1.0), Some(100.0)),
        (Some(100.0), Some(1.0)),
        (Some(2.0), Some(2.0)),
    ])
    .expect("paired composite summary must exist");
    assert_eq!(paired.sample_count, 3);
    assert_eq!(paired.min, 4.0);
    assert_eq!(paired.median, 101.0);
    assert_eq!(paired.max, 101.0);
}

#[test]
fn late_counter_perturbation_and_actual_stage_mutation_fail_before_publication() {
    let _guard = MEASUREMENT_LOCK
        .lock()
        .expect("measurement mutex poisoned; start a fresh exclusive run");

    let perturb_dir = TempDir::new().expect("create perturbation report temp dir");
    let perturb_path = perturb_dir.path().join("perturb_normal_count.json");
    let perturb_lock = Mutex::new(SharedReportState::default());
    let perturb_result = run_fixture_entry(
        FixtureKind::SmallComposed,
        1,
        Some(&perturb_path),
        &perturb_lock,
        &[FixtureKind::SmallComposed],
        MatrixFaultInjection::PerturbRecordedNormalCount {
            variant: SourceFormatVariant::UsdaOwned,
            load_policy: LoadPolicyMode::LoadAll,
            cache_state: CacheState::Cold,
            repetition: 1,
        },
        build_and_qualify_fixture,
    );
    assert!(
        perturb_result.is_err(),
        "late normal_count perturbation must fail matrix qualification"
    );

    let perturb_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&perturb_path).expect("read perturbation report"))
            .expect("parse perturbation report JSON");
    assert_eq!(perturb_json["schema"], REPORT_SCHEMA);
    assert_eq!(perturb_json["decision_eligible"], false);
    assert_eq!(
        perturb_json["fixture_outcomes"]["small_composed"]["outcome"],
        "qualified"
    );
    assert_eq!(
        perturb_json["fixture_outcomes"]["small_composed"]["matrix_status"]["status"],
        "failed"
    );
    assert_eq!(
        perturb_json["fixture_outcomes"]["small_composed"]["decision_eligible"],
        false
    );
    let perturb_row = perturb_json["samples"]
        .as_array()
        .expect("samples array")
        .iter()
        .find(|entry| {
            entry["variant"] == "usda_owned"
                && entry["load_policy"] == "load_all"
                && entry["cache_state"] == "cold"
                && entry["repetition"] == 1
        })
        .expect("perturbed sample row persisted");
    assert_eq!(perturb_row["status"]["state"], "invalid");
    let perturb_reason = perturb_row["status"]["reason"]
        .as_str()
        .expect("perturbed invalid reason string");
    assert!(
        perturb_reason.contains("normal_count")
            && perturb_reason.contains("expected")
            && perturb_reason.contains("actual"),
        "expected normal_count mismatch with expected/actual values, got: {perturb_reason}"
    );
    let perturb_summary = perturb_json["summaries"]
        .as_array()
        .expect("summaries array")
        .iter()
        .find(|entry| {
            entry["variant"] == "usda_owned"
                && entry["load_policy"] == "load_all"
                && entry["cache_state"] == "cold"
        })
        .expect("perturbed bucket summary persisted");
    assert_eq!(perturb_summary["valid_count"], 0);
    assert_eq!(perturb_summary["invalid_count"], 1);
    assert!(perturb_summary["stage_open"].is_null());
    assert!(perturb_summary["save_regen_ratio_of_medians"].is_null());
    assert!(perturb_summary["save_regen_within_sample_ratio_median"].is_null());

    let mutate_dir = TempDir::new().expect("create mutation report temp dir");
    let mutate_path = mutate_dir.path().join("equal_count_mutation.json");
    let mutate_lock = Mutex::new(SharedReportState::default());
    let mutate_result = run_fixture_entry(
        FixtureKind::SmallComposed,
        1,
        Some(&mutate_path),
        &mutate_lock,
        &[FixtureKind::SmallComposed],
        MatrixFaultInjection::MutateActualStageValueEqualCount {
            variant: SourceFormatVariant::UsdaOwned,
            load_policy: LoadPolicyMode::LoadAll,
            cache_state: CacheState::Cold,
            repetition: 1,
        },
        build_and_qualify_fixture,
    );
    assert!(
        mutate_result.is_err(),
        "equal-count metadata mutation must fail matrix qualification"
    );

    let mutate_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&mutate_path).expect("read mutation report"))
            .expect("parse mutation report JSON");
    assert_eq!(mutate_json["schema"], REPORT_SCHEMA);
    assert_eq!(mutate_json["decision_eligible"], false);
    assert_eq!(
        mutate_json["fixture_outcomes"]["small_composed"]["matrix_status"]["status"],
        "failed"
    );
    assert_eq!(
        mutate_json["fixture_outcomes"]["small_composed"]["decision_eligible"],
        false
    );
    let mutate_row = mutate_json["samples"]
        .as_array()
        .expect("samples array")
        .iter()
        .find(|entry| {
            entry["variant"] == "usda_owned"
                && entry["load_policy"] == "load_all"
                && entry["cache_state"] == "cold"
                && entry["repetition"] == 1
        })
        .expect("mutated sample row persisted");
    assert_eq!(mutate_row["status"]["state"], "invalid");
    let mutate_reason = mutate_row["status"]["reason"]
        .as_str()
        .expect("mutated invalid reason string");
    assert!(
        mutate_reason.contains("actual_stage_qualification"),
        "expected typed actual stage qualification failure, got: {mutate_reason}"
    );
    let mutate_summary = mutate_json["summaries"]
        .as_array()
        .expect("summaries array")
        .iter()
        .find(|entry| {
            entry["variant"] == "usda_owned"
                && entry["load_policy"] == "load_all"
                && entry["cache_state"] == "cold"
        })
        .expect("mutated bucket summary persisted");
    assert_eq!(mutate_summary["valid_count"], 0);
    assert_eq!(mutate_summary["invalid_count"], 1);
    assert!(mutate_summary["stage_open"].is_null());
    assert!(mutate_summary["save_regen_ratio_of_medians"].is_null());
}

#[test]
fn initial_fixture_qualification_failure_persists_structured_outcome() {
    let _guard = MEASUREMENT_LOCK
        .lock()
        .expect("measurement mutex poisoned; start a fresh exclusive run");

    let single_dir = TempDir::new().expect("create single-fixture failure report dir");
    let single_path = single_dir.path().join("single_failure.json");
    let single_lock = Mutex::new(SharedReportState::default());
    let single_err = run_fixture_entry(
        FixtureKind::SmallComposed,
        1,
        Some(&single_path),
        &single_lock,
        &[FixtureKind::SmallComposed],
        MatrixFaultInjection::None,
        |_| Err(anyhow!("simulated initial fixture build error")),
    )
    .expect_err("failing fixture builder must return Err after persisting structured outcome");
    assert!(
        single_err
            .to_string()
            .contains("simulated initial fixture build error"),
        "unexpected error: {single_err}"
    );

    let single_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&single_path).expect("read single failure JSON"))
            .expect("parse single failure JSON");
    assert_eq!(single_json["schema"], REPORT_SCHEMA);
    assert_eq!(single_json["decision_eligible"], false);
    assert!(
        single_json["run_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "run_id must be non-empty"
    );
    let single_outcome = &single_json["fixture_outcomes"]["small_composed"];
    assert_eq!(single_outcome["outcome"], "qualification_failed");
    assert_eq!(single_outcome["fixture"], "small_composed");
    assert_eq!(single_outcome["stage"], "build_or_qualification");
    assert!(
        single_outcome["reason"]
            .as_str()
            .is_some_and(|r| r.contains("simulated initial fixture build error"))
    );
    assert!(
        single_json["samples"]
            .as_array()
            .expect("samples array")
            .is_empty(),
        "failed initial fixture build must emit zero sample rows"
    );

    let partial_dir = TempDir::new().expect("create partial multi-fixture report dir");
    let partial_path = partial_dir.path().join("partial_run.json");
    let partial_lock = Mutex::new(SharedReportState::default());
    let expected_pair = [FixtureKind::SmallComposed, FixtureKind::GeometryHeavy];

    let first_report = run_fixture_entry(
        FixtureKind::SmallComposed,
        1,
        Some(&partial_path),
        &partial_lock,
        &expected_pair,
        MatrixFaultInjection::None,
        build_and_qualify_fixture,
    )
    .expect("small_composed baseline matrix must succeed");
    assert!(
        !first_report.decision_eligible,
        "report must not be decision_eligible while geometry_heavy is still missing"
    );

    let second_err = run_fixture_entry(
        FixtureKind::GeometryHeavy,
        1,
        Some(&partial_path),
        &partial_lock,
        &expected_pair,
        MatrixFaultInjection::None,
        |_| Err(anyhow!("simulated geometry_heavy qualification failure")),
    )
    .expect_err("failing second fixture must return Err after persisting partial run report");
    assert!(
        second_err
            .to_string()
            .contains("simulated geometry_heavy qualification failure"),
        "unexpected error: {second_err}"
    );

    let partial_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&partial_path).expect("read partial run JSON"))
            .expect("parse partial run JSON");
    assert_eq!(partial_json["schema"], REPORT_SCHEMA);
    assert_eq!(partial_json["decision_eligible"], false);
    assert_eq!(
        partial_json["fixture_outcomes"]["small_composed"]["outcome"],
        "qualified"
    );
    assert_eq!(
        partial_json["fixture_outcomes"]["small_composed"]["decision_eligible"],
        true
    );
    let geom_outcome = &partial_json["fixture_outcomes"]["geometry_heavy"];
    assert_eq!(geom_outcome["outcome"], "qualification_failed");
    assert_eq!(geom_outcome["fixture"], "geometry_heavy");
    assert!(
        geom_outcome["reason"]
            .as_str()
            .is_some_and(|r| r.contains("simulated geometry_heavy qualification failure"))
    );
    let partial_samples = partial_json["samples"].as_array().expect("samples array");
    assert!(
        partial_samples
            .iter()
            .any(|row| row["fixture"] == "small_composed"),
        "qualified small_composed sample rows must be preserved"
    );
    assert!(
        !partial_samples
            .iter()
            .any(|row| row["fixture"] == "geometry_heavy"),
        "failed geometry_heavy qualification must emit zero sample rows"
    );
}
