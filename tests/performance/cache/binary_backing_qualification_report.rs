//! Allocator instrumentation, diagnostic OS memory counters, statistical
//! summaries, and atomic JSON report persistence for the binary-backing
//! qualification benchmark.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;
use tempfile::{NamedTempFile, TempDir};

use super::source_format_qualification::FixtureKind;

pub(super) const REPORT_SCHEMA: &str = "usdhub.binary_backing_qualification.v1";
const OPENUSD_PIN_REV: &str = "29e87dd149aba54dd9f2bd400bf86e9504d46dfc";
const DEFAULT_REPS: usize = 1;
const REPS_ENV: &str = "USDHUB_QUALIFICATION_REPS";
const OUT_ENV: &str = "USDHUB_QUALIFICATION_OUT";
const REQUIRE_OUT_ENV: &str = "USDHUB_QUALIFICATION_REQUIRE_OUT";
#[cfg(debug_assertions)]
const BUILD_PROFILE: &str = "debug";
#[cfg(not(debug_assertions))]
const BUILD_PROFILE: &str = "release";
const CACHE_COPY_POLICY: &str = "fresh_directory_copy_per_rep_no_os_page_cache_drop";
const ISOLATION_MODE: &str = "in_process_mutex_serialized_allocator_recommended_single_test_thread";
const VARIANT_ORDER_POLICY: &str = "rotated_per_repetition_mod_3";
const HEAP_SCOPE_NOTE: &str = "process_global_allocator";
const GPU_NOTE: &str = "headless_no_gpu_device_queried";
const BOUNDED_OPEN_PEAK_HEAP_NOTE: &str =
    "comparable_in_process_peak_heap_delta_across_source_capture_lookup_qualify_and_stage_open";
pub(super) const OS_PEAK_WORKING_SET_NOTE: &str =
    "process_lifetime_hwm_not_reset_per_sample_in_process; excluded_from_memory_decision";
pub(super) const UNAVAILABLE_DELIVERED_GPU_FRAME: &str = "headless test harness has no GPU swapchain or media encoder; headless_projection_unseeded_proxy is reported separately and not counted as a delivered frame";

const TIMED_PHASE_KEYS: [&str; 14] = [
    "source_capture",
    "lookup_qualify",
    "stage_open",
    "source_proof_fingerprint",
    "traversal_and_types",
    "selective_bim_read",
    "full_geometry_arrays",
    "headless_projection_unseeded_proxy",
    "headless_projection_seed_setup_proxy",
    "headless_projection_seeded_proxy",
    "canonical_readiness_proxy",
    "live_edit_without_rebuild",
    "save_usda",
    "regen_usdc",
];

#[cfg(windows)]
pub(super) const MEMORY_METHOD_NOTE: &str = "win32_k32_get_process_memory_info";
#[cfg(target_os = "linux")]
pub(super) const MEMORY_METHOD_NOTE: &str = "proc_self_status_and_stat";
#[cfg(not(any(windows, target_os = "linux")))]
pub(super) const MEMORY_METHOD_NOTE: &str = "process_memory_counters_unavailable_on_platform";

/// Tracks live and peak bytes across the process global allocator.
pub(super) struct TrackingAllocator {
    current_bytes: AtomicU64,
    peak_bytes: AtomicU64,
}

impl TrackingAllocator {
    fn record_alloc(&self, size: usize) {
        let sz = u64::try_from(size).unwrap_or(u64::MAX);
        let cur = self
            .current_bytes
            .fetch_add(sz, Ordering::Relaxed)
            .saturating_add(sz);
        let mut peak = self.peak_bytes.load(Ordering::Relaxed);
        while cur > peak {
            match self.peak_bytes.compare_exchange_weak(
                peak,
                cur,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(obs) => peak = obs,
            }
        }
    }

    fn record_dealloc(&self, size: usize) {
        let sz = u64::try_from(size).unwrap_or(u64::MAX);
        let _ = self
            .current_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(sz))
            });
    }

    pub(super) fn reset_peak(&self) -> u64 {
        let cur = self.current_bytes.load(Ordering::Relaxed);
        self.peak_bytes.store(cur, Ordering::Relaxed);
        cur
    }

    pub(super) fn snapshot(&self) -> (u64, u64) {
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
pub(super) static ALLOCATOR: TrackingAllocator = TrackingAllocator {
    current_bytes: AtomicU64::new(0),
    peak_bytes: AtomicU64::new(0),
};

static RUN_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static REPORT_STATE: OnceLock<Mutex<SharedReportState>> = OnceLock::new();

pub(super) fn shared_report_state() -> &'static Mutex<SharedReportState> {
    REPORT_STATE.get_or_init(|| Mutex::new(SharedReportState::default()))
}

fn next_run_id() -> String {
    let seq = RUN_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("pid{}-seq{seq}-ns{nanos}", std::process::id())
}

/// Diagnostic OS resident memory and page-fault counters (never used for memory gating).
#[derive(Clone, Copy, Debug)]
pub(super) struct ProcessMemoryCounters {
    pub(super) working_set_bytes: u64,
    pub(super) peak_working_set_bytes: u64,
    pub(super) page_faults: u64,
}

impl ProcessMemoryCounters {
    #[cfg(windows)]
    pub(super) fn read() -> Option<Self> {
        let mut c = win32::ProcessMemoryCounters::default();
        let size = u32::try_from(std::mem::size_of::<win32::ProcessMemoryCounters>()).ok()?;
        c.cb = size;
        // SAFETY: `c` is writable with exact byte size `size`, and
        // `GetCurrentProcess` returns the calling process pseudo-handle.
        let ok =
            unsafe { win32::K32GetProcessMemoryInfo(win32::GetCurrentProcess(), &raw mut c, size) };
        (ok != 0).then_some(Self {
            working_set_bytes: u64::try_from(c.working_set_size).unwrap_or(u64::MAX),
            peak_working_set_bytes: u64::try_from(c.peak_working_set_size).unwrap_or(u64::MAX),
            page_faults: u64::from(c.page_fault_count),
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn read() -> Option<Self> {
        let stat = fs::read_to_string("/proc/self/stat").ok()?;
        let page_faults = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(7)?
            .parse::<u64>()
            .ok()?;
        let status = fs::read_to_string("/proc/self/status").ok()?;
        let kib = |k: &str| {
            status
                .lines()
                .find(|l| l.starts_with(k))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
        };
        Some(Self {
            working_set_bytes: kib("VmRSS:")?.saturating_mul(1024),
            peak_working_set_bytes: kib("VmHWM:")?.saturating_mul(1024),
            page_faults,
        })
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub(super) fn read() -> Option<Self> {
        None
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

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
pub(super) enum BackingVariant {
    CanonicalUsdaBaseline,
    BinaryBackedOwned,
    BinaryBackedMapped,
}

impl BackingVariant {
    const ALL: [Self; 3] = [
        Self::CanonicalUsdaBaseline,
        Self::BinaryBackedOwned,
        Self::BinaryBackedMapped,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::CanonicalUsdaBaseline => "canonical_usda_baseline",
            Self::BinaryBackedOwned => "binary_backed_owned",
            Self::BinaryBackedMapped => "binary_backed_mapped",
        }
    }

    pub(super) fn rotated(rep: usize) -> [Self; 3] {
        let o = rep % 3;
        [Self::ALL[o], Self::ALL[(o + 1) % 3], Self::ALL[(o + 2) % 3]]
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CacheState {
    Cold,
    Warm,
}

impl CacheState {
    pub(super) const ALL: [Self; 2] = [Self::Cold, Self::Warm];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum SampleStatus {
    Valid,
    Unsupported { reason: String },
    Invalid { reason: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct SemanticCounts {
    pub(super) prim_count: usize,
    pub(super) bim_prim_count: usize,
    pub(super) bim_property_count: usize,
    pub(super) mesh_count: usize,
    pub(super) vertex_count: usize,
    pub(super) face_count: usize,
    pub(super) index_count: usize,
    pub(super) normal_count: usize,
    pub(super) variant_selection_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct PhaseMeasurement {
    pub(super) duration_ms: f64,
    pub(super) retained_heap_delta_bytes: i64,
    pub(super) peak_heap_delta_bytes: u64,
    pub(super) retained_heap_end_bytes: u64,
    pub(super) peak_heap_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum PhaseOutcome {
    Measured(PhaseMeasurement),
    Unavailable { reason: String },
}

impl PhaseOutcome {
    pub(super) fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    pub(super) fn as_measured(&self) -> Option<&PhaseMeasurement> {
        match self {
            Self::Measured(m) => Some(m),
            Self::Unavailable { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct FileDigestRecord {
    pub(super) relative_path: String,
    pub(super) byte_len: u64,
    pub(super) blake3: String,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct FixtureMetadata {
    pub(super) fixture: String,
    pub(super) qualified_load_all_prims: usize,
    pub(super) qualified_load_none_prims: usize,
    pub(super) usda_total_bytes: u64,
    pub(super) mirror_usdc_total_bytes: u64,
    pub(super) usda_files: Vec<FileDigestRecord>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum FixtureOutcome {
    Qualified {
        metadata: FixtureMetadata,
        passed: bool,
        decision_eligible: bool,
        failure_reasons: Vec<String>,
    },
    QualificationFailed {
        fixture: String,
        stage: String,
        reason: String,
    },
}

impl FixtureOutcome {
    pub(super) fn fixture_name(&self) -> &str {
        match self {
            Self::Qualified { metadata, .. } => &metadata.fixture,
            Self::QualificationFailed { fixture, .. } => fixture,
        }
    }

    pub(super) fn is_decision_eligible(&self) -> bool {
        matches!(
            self,
            Self::Qualified {
                passed: true,
                decision_eligible: true,
                ..
            }
        )
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct SampleCounters {
    pub(super) admitted_canonical_layers: usize,
    pub(super) admitted_visual_layers: usize,
    pub(super) mapped_canonical_layers: usize,
    pub(super) mapped_visual_layers: usize,
    pub(super) bounded_open_peak_heap_bytes: Option<u64>,
    pub(super) stage_open_only_peak_heap_bytes: Option<u64>,
    pub(super) retained_live_stage_heap_bytes: Option<i64>,
    pub(super) diagnostic_instant_working_set_bytes: Option<u64>,
    pub(super) diagnostic_process_lifetime_peak_working_set_bytes: Option<u64>,
    pub(super) diagnostic_process_lifetime_page_faults: Option<u64>,
    pub(super) semantic: Option<SemanticCounts>,
    pub(super) unseeded_projected_entities: Option<usize>,
    pub(super) seeded_projected_entities: Option<usize>,
    pub(super) seeded_mesh_count: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct SampleRecord {
    pub(super) fixture: String,
    pub(super) variant: BackingVariant,
    pub(super) cache_state: CacheState,
    pub(super) repetition: usize,
    pub(super) variant_order_position: usize,
    pub(super) status: SampleStatus,
    pub(super) eligible_usda_layers: usize,
    pub(super) expected_non_root_layers: usize,
    pub(super) os_peak_working_set_eligible_for_decision: bool,
    pub(super) os_peak_working_set_note: &'static str,
    pub(super) memory_method: &'static str,
    pub(super) source_total_bytes: u64,
    pub(super) mirror_usdc_total_bytes: u64,
    pub(super) delivered_gpu_first_frame: PhaseOutcome,
    #[serde(flatten)]
    pub(super) counters: SampleCounters,
    #[serde(flatten)]
    pub(super) phases: BTreeMap<&'static str, PhaseOutcome>,
}

impl SampleRecord {
    pub(super) fn apply_diagnostic_counters(&mut self, counters: Option<ProcessMemoryCounters>) {
        self.counters.diagnostic_instant_working_set_bytes = counters.map(|c| c.working_set_bytes);
        self.counters
            .diagnostic_process_lifetime_peak_working_set_bytes =
            counters.map(|c| c.peak_working_set_bytes);
        self.counters.diagnostic_process_lifetime_page_faults = counters.map(|c| c.page_faults);
        self.os_peak_working_set_eligible_for_decision = false;
        self.os_peak_working_set_note = OS_PEAK_WORKING_SET_NOTE;
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ScalarSummary {
    pub(super) min: f64,
    pub(super) median: f64,
    pub(super) max: f64,
    pub(super) sample_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct MetricSummary {
    pub(super) valid_count: usize,
    pub(super) min_ms: f64,
    pub(super) median_ms: f64,
    pub(super) max_ms: f64,
    pub(super) median_peak_heap_delta_bytes: f64,
    pub(super) median_retained_heap_delta_bytes: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct BucketSummary {
    pub(super) fixture: String,
    pub(super) variant: BackingVariant,
    pub(super) cache_state: CacheState,
    pub(super) total_samples: usize,
    pub(super) valid_count: usize,
    pub(super) unsupported_count: usize,
    pub(super) invalid_count: usize,
    pub(super) unsupported_reasons: Vec<String>,
    pub(super) all_layers_admitted_samples: usize,
    pub(super) mapped_provenance_verified_samples: usize,
    pub(super) source_total_bytes: u64,
    pub(super) mirror_usdc_total_bytes: u64,
    pub(super) disk_footprint_ratio: Option<f64>,
    pub(super) qualify_plus_stage_open_ms: Option<ScalarSummary>,
    pub(super) bounded_open_peak_heap_bytes: Option<ScalarSummary>,
    pub(super) stage_open_only_peak_heap_bytes: Option<ScalarSummary>,
    pub(super) retained_live_stage_heap_bytes: Option<ScalarSummary>,
    pub(super) save_regen_ratio_of_medians: Option<f64>,
    #[serde(flatten)]
    pub(super) phases: BTreeMap<&'static str, MetricSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct VariantComparison {
    pub(super) fixture: String,
    pub(super) cache_state: CacheState,
    pub(super) candidate_variant: BackingVariant,
    pub(super) baseline_stage_open_median_ms: Option<f64>,
    pub(super) candidate_qualify_plus_open_median_ms: Option<f64>,
    pub(super) candidate_stage_open_only_median_ms: Option<f64>,
    pub(super) readiness_wall_reduction_qualify_plus_open_pct: Option<f64>,
    pub(super) readiness_wall_reduction_stage_open_only_pct: Option<f64>,
    pub(super) baseline_bounded_open_peak_heap_bytes: Option<f64>,
    pub(super) candidate_bounded_open_peak_heap_bytes: Option<f64>,
    pub(super) peak_heap_reduction_bounded_open_pct: Option<f64>,
    pub(super) baseline_stage_open_only_peak_heap_bytes: Option<f64>,
    pub(super) candidate_stage_open_only_peak_heap_bytes: Option<f64>,
    pub(super) peak_heap_reduction_stage_open_only_pct: Option<f64>,
    pub(super) baseline_retained_live_stage_heap_bytes: Option<f64>,
    pub(super) candidate_retained_live_stage_heap_bytes: Option<f64>,
    pub(super) retained_live_stage_heap_reduction_pct: Option<f64>,
    pub(super) save_regen_ratio_of_medians: Option<f64>,
    pub(super) disk_footprint_ratio: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct EnvironmentInfo {
    pub(super) os: &'static str,
    pub(super) arch: &'static str,
    pub(super) cpu_parallelism: Option<usize>,
    pub(super) cpu_identifier: String,
    pub(super) gpu_note: &'static str,
    pub(super) build_profile: &'static str,
    pub(super) git_sha: String,
    pub(super) git_dirty: Option<bool>,
    pub(super) openusd_pin_rev: &'static str,
    pub(super) repetitions: usize,
    pub(super) isolation_mode: &'static str,
    pub(super) cache_copy_policy: &'static str,
    pub(super) variant_order_policy: &'static str,
    pub(super) heap_scope: &'static str,
    pub(super) bounded_open_peak_heap_note: &'static str,
    pub(super) memory_method: &'static str,
    pub(super) os_peak_working_set_note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct QualificationReport {
    pub(super) schema: &'static str,
    pub(super) run_id: String,
    pub(super) expected_fixtures: Vec<String>,
    pub(super) decision_eligible: bool,
    pub(super) environment: EnvironmentInfo,
    pub(super) fixture_outcomes: BTreeMap<String, FixtureOutcome>,
    pub(super) samples: Vec<SampleRecord>,
    pub(super) summaries: Vec<BucketSummary>,
    pub(super) comparisons: Vec<VariantComparison>,
}

pub(super) struct SharedReportState {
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

pub(super) fn measure_phase<T>(
    operation: impl FnOnce() -> Result<T>,
) -> Result<(T, PhaseMeasurement)> {
    let start_bytes = ALLOCATOR.reset_peak();
    let started = Instant::now();
    let value = operation()?;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (end_bytes, peak_bytes) = ALLOCATOR.snapshot();
    let retained_delta = i128::from(end_bytes) - i128::from(start_bytes);
    Ok((
        value,
        PhaseMeasurement {
            duration_ms,
            retained_heap_delta_bytes: retained_delta
                .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                as i64,
            peak_heap_delta_bytes: peak_bytes.saturating_sub(start_bytes),
            retained_heap_end_bytes: end_bytes,
            peak_heap_bytes: peak_bytes,
        },
    ))
}

pub(super) fn configured_repetitions() -> usize {
    match std::env::var(REPS_ENV) {
        Ok(raw) => {
            let parsed = raw
                .trim()
                .parse::<usize>()
                .unwrap_or_else(|err| panic!("invalid {REPS_ENV}={raw:?}: {err}"));
            assert!(parsed >= 1, "{REPS_ENV} must be >= 1, got {parsed}");
            parsed
        }
        Err(_) => DEFAULT_REPS,
    }
}

pub(super) fn resolve_output_path(explicit_output_path: Option<&Path>) -> Result<Option<PathBuf>> {
    let required = std::env::var(REQUIRE_OUT_ENV)
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    let resolved = explicit_output_path.map(Path::to_path_buf).or_else(|| {
        std::env::var(OUT_ENV)
            .ok()
            .and_then(|raw| (!raw.trim().is_empty()).then(|| PathBuf::from(raw.trim())))
    });
    ensure!(
        !required || resolved.is_some(),
        "{REQUIRE_OUT_ENV} requires a non-empty output path via parameter or {OUT_ENV}"
    );
    Ok(resolved)
}

fn run_git_stdout(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn cpu_identifier() -> String {
    #[cfg(windows)]
    if let Ok(v) = std::env::var("PROCESSOR_IDENTIFIER")
        && !v.trim().is_empty()
    {
        return v.trim().to_owned();
    }
    #[cfg(target_os = "linux")]
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            if let Some((_, val)) = line
                .strip_prefix("model name")
                .and_then(|r| r.split_once(':'))
                && !val.trim().is_empty()
            {
                return val.trim().to_owned();
            }
        }
    }
    "unknown".to_owned()
}

pub(super) fn environment_info(repetitions: usize) -> EnvironmentInfo {
    EnvironmentInfo {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        cpu_parallelism: std::thread::available_parallelism()
            .ok()
            .map(std::num::NonZeroUsize::get),
        cpu_identifier: cpu_identifier(),
        gpu_note: GPU_NOTE,
        build_profile: BUILD_PROFILE,
        git_sha: run_git_stdout(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned()),
        git_dirty: run_git_stdout(&["status", "--porcelain"]).map(|s| !s.is_empty()),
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

fn summarize_scalars(values: &[f64]) -> Option<ScalarSummary> {
    if values.is_empty() {
        return None;
    }
    let mut s = values.to_vec();
    s.sort_by(f64::total_cmp);
    let m = s.len() / 2;
    let median = if s.len() % 2 == 1 {
        s[m]
    } else {
        (s[m - 1] + s[m]) / 2.0
    };
    Some(ScalarSummary {
        min: s[0],
        median,
        max: s[s.len() - 1],
        sample_count: s.len(),
    })
}

fn summarize_metric<'a>(
    outcomes: impl Iterator<Item = Option<&'a PhaseOutcome>>,
) -> Option<MetricSummary> {
    let (mut dur, mut pk, mut ret) = (Vec::new(), Vec::new(), Vec::new());
    for m in outcomes.flatten().filter_map(PhaseOutcome::as_measured) {
        dur.push(m.duration_ms);
        pk.push(m.peak_heap_delta_bytes as f64);
        ret.push(m.retained_heap_delta_bytes as f64);
    }
    let stats = summarize_scalars(&dur)?;
    Some(MetricSummary {
        valid_count: stats.sample_count,
        min_ms: stats.min,
        median_ms: stats.median,
        max_ms: stats.max,
        median_peak_heap_delta_bytes: summarize_scalars(&pk)?.median,
        median_retained_heap_delta_bytes: summarize_scalars(&ret)?.median,
    })
}

fn reduction_pct(baseline: Option<f64>, candidate: Option<f64>) -> Option<f64> {
    match (baseline, candidate) {
        (Some(base), Some(cand)) if base > 0.0 => Some(((base - cand) / base) * 100.0),
        _ => None,
    }
}

fn build_summaries(samples: &[SampleRecord]) -> Vec<BucketSummary> {
    let mut buckets: BTreeMap<(String, BackingVariant, CacheState), Vec<&SampleRecord>> =
        BTreeMap::new();
    for s in samples {
        buckets
            .entry((s.fixture.clone(), s.variant, s.cache_state))
            .or_default()
            .push(s);
    }
    let mut summaries = Vec::with_capacity(buckets.len());
    for ((fixture, variant, cache_state), group) in buckets {
        let mut valid = Vec::new();
        let (mut unsupported_count, mut invalid_count) = (0usize, 0usize);
        let mut unsupported_set = BTreeSet::new();
        for &s in &group {
            match &s.status {
                SampleStatus::Valid => valid.push(s),
                SampleStatus::Unsupported { reason } => {
                    unsupported_count += 1;
                    unsupported_set.insert(reason.clone());
                }
                SampleStatus::Invalid { .. } => invalid_count += 1,
            }
        }
        let first = group[0];
        let phases: BTreeMap<_, _> = TIMED_PHASE_KEYS
            .into_iter()
            .filter_map(|k| Some((k, summarize_metric(valid.iter().map(|s| s.phases.get(k)))?)))
            .collect();
        let collect = |f: fn(&SampleRecord) -> Option<f64>| {
            summarize_scalars(&valid.iter().filter_map(|s| f(s)).collect::<Vec<_>>())
        };
        let save_regen = match (phases.get("save_usda"), phases.get("regen_usdc")) {
            (Some(s), Some(r)) if s.median_ms > 0.0 => Some(r.median_ms / s.median_ms),
            _ => None,
        };
        let count_valid = |p: fn(&SampleRecord) -> bool| valid.iter().filter(|s| p(s)).count();
        summaries.push(BucketSummary {
            fixture,
            variant,
            cache_state,
            total_samples: group.len(),
            valid_count: valid.len(),
            unsupported_count,
            invalid_count,
            unsupported_reasons: unsupported_set.into_iter().collect(),
            all_layers_admitted_samples: count_valid(|s| {
                s.counters.admitted_canonical_layers == s.eligible_usda_layers
                    && s.counters.admitted_visual_layers == s.eligible_usda_layers
            }),
            mapped_provenance_verified_samples: count_valid(|s| {
                s.expected_non_root_layers > 0
                    && s.counters.mapped_canonical_layers == s.expected_non_root_layers
                    && s.counters.mapped_visual_layers == s.expected_non_root_layers
            }),
            source_total_bytes: first.source_total_bytes,
            mirror_usdc_total_bytes: first.mirror_usdc_total_bytes,
            disk_footprint_ratio: (first.source_total_bytes > 0)
                .then(|| first.mirror_usdc_total_bytes as f64 / first.source_total_bytes as f64),
            qualify_plus_stage_open_ms: collect(|s| {
                let open = s.phases.get("stage_open")?.as_measured()?.duration_ms;
                let q = s
                    .phases
                    .get("lookup_qualify")
                    .and_then(PhaseOutcome::as_measured)
                    .map_or(0.0, |m| m.duration_ms);
                Some(q + open)
            }),
            bounded_open_peak_heap_bytes: collect(|s| {
                s.counters.bounded_open_peak_heap_bytes.map(|v| v as f64)
            }),
            stage_open_only_peak_heap_bytes: collect(|s| {
                s.counters.stage_open_only_peak_heap_bytes.map(|v| v as f64)
            }),
            retained_live_stage_heap_bytes: collect(|s| {
                s.counters.retained_live_stage_heap_bytes.map(|v| v as f64)
            }),
            save_regen_ratio_of_medians: save_regen,
            phases,
        });
    }
    summaries
}

fn build_comparisons(summaries: &[BucketSummary]) -> Vec<VariantComparison> {
    let by_key: BTreeMap<_, _> = summaries
        .iter()
        .map(|s| ((s.fixture.as_str(), s.variant, s.cache_state), s))
        .collect();
    let smed = |s: &Option<ScalarSummary>| s.as_ref().map(|v| v.median);
    summaries
        .iter()
        .filter(|s| s.variant != BackingVariant::CanonicalUsdaBaseline)
        .map(|cand| {
            let base = by_key
                .get(&(
                    cand.fixture.as_str(),
                    BackingVariant::CanonicalUsdaBaseline,
                    cand.cache_state,
                ))
                .copied();
            let base_open = base.and_then(|b| b.phases.get("stage_open").map(|m| m.median_ms));
            let cand_q_open = smed(&cand.qualify_plus_stage_open_ms);
            let cand_open = cand.phases.get("stage_open").map(|m| m.median_ms);
            let cmp = |f: fn(&BucketSummary) -> &Option<ScalarSummary>| {
                let (b, c) = (base.and_then(|x| smed(f(x))), smed(f(cand)));
                (b, c, reduction_pct(b, c))
            };
            let (b_pk, c_pk, pk_red) = cmp(|x| &x.bounded_open_peak_heap_bytes);
            let (b_opk, c_opk, opk_red) = cmp(|x| &x.stage_open_only_peak_heap_bytes);
            let (b_ret, c_ret, ret_red) = cmp(|x| &x.retained_live_stage_heap_bytes);
            VariantComparison {
                fixture: cand.fixture.clone(),
                cache_state: cand.cache_state,
                candidate_variant: cand.variant,
                baseline_stage_open_median_ms: base_open,
                candidate_qualify_plus_open_median_ms: cand_q_open,
                candidate_stage_open_only_median_ms: cand_open,
                readiness_wall_reduction_qualify_plus_open_pct: reduction_pct(
                    base_open,
                    cand_q_open,
                ),
                readiness_wall_reduction_stage_open_only_pct: reduction_pct(base_open, cand_open),
                baseline_bounded_open_peak_heap_bytes: b_pk,
                candidate_bounded_open_peak_heap_bytes: c_pk,
                peak_heap_reduction_bounded_open_pct: pk_red,
                baseline_stage_open_only_peak_heap_bytes: b_opk,
                candidate_stage_open_only_peak_heap_bytes: c_opk,
                peak_heap_reduction_stage_open_only_pct: opk_red,
                baseline_retained_live_stage_heap_bytes: b_ret,
                candidate_retained_live_stage_heap_bytes: c_ret,
                retained_live_stage_heap_reduction_pct: ret_red,
                save_regen_ratio_of_medians: cand.save_regen_ratio_of_medians,
                disk_footprint_ratio: cand.disk_footprint_ratio,
            }
        })
        .collect()
}

fn print_summary_table(fixture: &str, summaries: &[BucketSummary]) {
    let fmt = |v: Option<f64>| v.map_or_else(|| "n/a".to_owned(), |n| format!("{n:.3}"));
    let mib = |s: &Option<ScalarSummary>| s.as_ref().map(|v| v.median / (1024.0 * 1024.0));
    println!("\n=== binary_backing_qualification: {fixture} (ms / MiB) ===");
    for r in summaries.iter().filter(|row| row.fixture == fixture) {
        let p = |k: &str| fmt(r.phases.get(k).map(|m| m.median_ms));
        println!(
            "{:<24} {:<5} {}/{}/{} cap={} q={} open={} q+o={} pk={} ret={}",
            r.variant.as_str(),
            r.cache_state.as_str(),
            r.valid_count,
            r.unsupported_count,
            r.invalid_count,
            p("source_capture"),
            p("lookup_qualify"),
            p("stage_open"),
            fmt(r.qualify_plus_stage_open_ms.as_ref().map(|s| s.median)),
            fmt(mib(&r.bounded_open_peak_heap_bytes)),
            fmt(mib(&r.retained_live_stage_heap_bytes)),
        );
    }
}

fn write_report_atomic(path: &Path, report: &QualificationReport) -> Result<()> {
    let parent = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let payload = serde_json::to_vec_pretty(report).context("serialize qualification report")?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(&payload)?;
    temp.flush()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

pub(super) fn normalized_path_key(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    if let Some(text) = resolved.to_str() {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(plain) = text.strip_prefix(r"\\?\")
            && plain.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(plain);
        }
    }
    resolved
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let (from, to) = (entry.path(), destination.join(entry.file_name()));
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub(super) fn prepare_cold_copy(source_dir: &Path) -> Result<TempDir> {
    let dir = TempDir::new().context("create cold fixture copy directory")?;
    copy_dir_recursive(source_dir, dir.path()).context("copy canonical fixture directory")?;
    Ok(dir)
}

pub(super) fn publish_fixture_report_with_lock(
    state_lock: &Mutex<SharedReportState>,
    output_path: Option<&Path>,
    expected_fixtures: &[FixtureKind],
    environment: EnvironmentInfo,
    outcome: FixtureOutcome,
    new_samples: Vec<SampleRecord>,
) -> Result<QualificationReport> {
    let mut state = state_lock
        .lock()
        .map_err(|_| anyhow!("report state mutex poisoned; start a fresh exclusive run"))?;
    for kind in expected_fixtures {
        let name = kind.as_str().to_owned();
        if !state.expected_fixtures.contains(&name) {
            state.expected_fixtures.push(name);
        }
    }
    let fixture_name = outcome.fixture_name().to_owned();
    state.fixture_outcomes.insert(fixture_name.clone(), outcome);
    state.samples.extend(new_samples);
    let summaries = build_summaries(&state.samples);
    let comparisons = build_comparisons(&summaries);
    print_summary_table(&fixture_name, &summaries);
    let decision_eligible = !state.expected_fixtures.is_empty()
        && state.expected_fixtures.iter().all(|n| {
            state
                .fixture_outcomes
                .get(n)
                .is_some_and(FixtureOutcome::is_decision_eligible)
        })
        && state
            .fixture_outcomes
            .values()
            .all(FixtureOutcome::is_decision_eligible);
    let report = QualificationReport {
        schema: REPORT_SCHEMA,
        run_id: state.run_id.clone(),
        expected_fixtures: state.expected_fixtures.clone(),
        decision_eligible,
        environment,
        fixture_outcomes: state.fixture_outcomes.clone(),
        samples: state.samples.clone(),
        summaries,
        comparisons,
    };
    if let Some(path) = output_path {
        write_report_atomic(path, &report)?;
    }
    Ok(report)
}
