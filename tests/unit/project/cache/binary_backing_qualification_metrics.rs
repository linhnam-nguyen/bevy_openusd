use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use openusd::ar::SharedBuffer;
use openusd::usda::TextWriter;
use serde::Serialize;
use usd_bevy::LiveStage;
use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource};

use super::super::*;
use super::harness::{
    EditorHarness, ManagedFixture, SceneKind, StageParity, inspect_stage, paused_queue,
};
use crate::cache::SceneCacheStore;
use crate::cache::layer_mirror::LayerMirrorStore;
use crate::project::storage::ProjectStorageLayout;

pub(super) const REPORT_SCHEMA: &str = "usdhub.end_to_end_binary_backing_qualification.v1";
pub(super) const DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES: usize = 32 * 1024;
const REPS_ENV: &str = "USDHUB_END_TO_END_QUALIFICATION_REPS";
const OUT_ENV: &str = "USDHUB_END_TO_END_QUALIFICATION_OUT";
const REQUIRE_OUT_ENV: &str = "USDHUB_END_TO_END_QUALIFICATION_REQUIRE_OUT";

#[derive(Clone, Debug, PartialEq)]
pub(super) enum QualificationDisableReason {
    Unqualified {
        detail: String,
    },
    MissingFunctionalProofs {
        detail: String,
    },
    UnsupportedEnvironment {
        detail: String,
    },
    RegressionDetected {
        detail: String,
    },
    MissingApprovedThresholds,
    InsufficientSamples {
        observed: usize,
        required: usize,
    },
    CostPolicyExceeded {
        detail: String,
    },
    NoMaterialBenefit {
        readiness_reduction_pct: f64,
        peak_heap_reduction_pct: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum QualificationDecision {
    Eligible(BinaryBackingProfile),
    Disabled { reason: QualificationDisableReason },
}

impl QualificationDecision {
    pub(super) fn active_profile(&self) -> Option<&BinaryBackingProfile> {
        match self {
            Self::Eligible(profile) if profile.matches_runtime_environment() => Some(profile),
            Self::Eligible(_) | Self::Disabled { .. } => None,
        }
    }

    pub(super) fn disable_reason(&self) -> Option<&QualificationDisableReason> {
        match self {
            Self::Disabled { reason } => Some(reason),
            Self::Eligible(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct QualificationThresholds {
    pub(super) min_samples: usize,
    pub(super) min_readiness_wall_reduction_pct: f64,
    pub(super) min_peak_heap_reduction_pct: f64,
    pub(super) max_save_regen_ratio: f64,
    pub(super) max_disk_footprint_ratio: f64,
}

impl QualificationThresholds {
    pub(super) fn owner_approved_defaults() -> Self {
        Self {
            min_samples: 7,
            min_readiness_wall_reduction_pct: 25.0,
            min_peak_heap_reduction_pct: 20.0,
            max_save_regen_ratio: 2.0,
            max_disk_footprint_ratio: 1.5,
        }
    }

    pub(super) fn is_valid(&self) -> bool {
        self.min_samples > 0
            && self.min_readiness_wall_reduction_pct.is_finite()
            && self.min_readiness_wall_reduction_pct >= 0.0
            && self.min_peak_heap_reduction_pct.is_finite()
            && self.min_peak_heap_reduction_pct >= 0.0
            && self.max_save_regen_ratio.is_finite()
            && self.max_save_regen_ratio > 0.0
            && self.max_disk_footprint_ratio.is_finite()
            && self.max_disk_footprint_ratio > 0.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct QualificationEvidence {
    pub(super) openusd_pin_rev: String,
    pub(super) recipe_id: String,
    pub(super) context_id: String,
    pub(super) platform_supported: bool,
    pub(super) functional_proofs_complete: bool,
    pub(super) missing_proof_detail: Option<String>,
    pub(super) regression_detail: Option<String>,
    pub(super) comparable_samples: usize,
    pub(super) baseline_readiness_median_ms: f64,
    pub(super) candidate_readiness_median_ms: f64,
    pub(super) baseline_peak_heap_median_bytes: f64,
    pub(super) candidate_peak_heap_median_bytes: f64,
    pub(super) save_usda_median_ms: f64,
    pub(super) regen_usdc_median_ms: f64,
    pub(super) canonical_usda_total_bytes: u64,
    pub(super) mirror_disk_total_bytes: u64,
    pub(super) candidate_profile: BinaryBackingProfile,
}

pub(super) fn qualify_binary_backing(
    evidence: &QualificationEvidence,
    thresholds: Option<&QualificationThresholds>,
) -> QualificationDecision {
    let disabled = |reason| QualificationDecision::Disabled { reason };
    if !evidence.functional_proofs_complete {
        if evidence.comparable_samples == 0 && evidence.missing_proof_detail.is_none() {
            return disabled(QualificationDisableReason::Unqualified {
                detail: "no_end_to_end_qualification_evidence_recorded".to_owned(),
            });
        }
        return disabled(QualificationDisableReason::MissingFunctionalProofs {
            detail: evidence
                .missing_proof_detail
                .clone()
                .unwrap_or_else(|| "incomplete_functional_proofs".to_owned()),
        });
    }

    if let Some(detail) = unsupported_environment_detail(evidence) {
        return disabled(QualificationDisableReason::UnsupportedEnvironment { detail });
    }

    if let Some(detail) = &evidence.regression_detail {
        return disabled(QualificationDisableReason::RegressionDetected {
            detail: detail.clone(),
        });
    }

    let Some(thresholds) = thresholds.filter(|t| t.is_valid()) else {
        return disabled(QualificationDisableReason::MissingApprovedThresholds);
    };

    if evidence.comparable_samples < thresholds.min_samples {
        return disabled(QualificationDisableReason::InsufficientSamples {
            observed: evidence.comparable_samples,
            required: thresholds.min_samples,
        });
    }

    if !has_valid_measurement_baselines(evidence) {
        return disabled(QualificationDisableReason::MissingFunctionalProofs {
            detail: "non_finite_or_non_positive_measurement_baseline".to_owned(),
        });
    }

    let save_regen_ratio = evidence.regen_usdc_median_ms / evidence.save_usda_median_ms;
    let disk_ratio =
        evidence.mirror_disk_total_bytes as f64 / evidence.canonical_usda_total_bytes as f64;
    if !save_regen_ratio.is_finite() || save_regen_ratio > thresholds.max_save_regen_ratio {
        return disabled(QualificationDisableReason::CostPolicyExceeded {
            detail: format!(
                "save_regen_ratio={save_regen_ratio:.3} exceeds max={:.3}",
                thresholds.max_save_regen_ratio
            ),
        });
    }
    if !disk_ratio.is_finite() || disk_ratio > thresholds.max_disk_footprint_ratio {
        return disabled(QualificationDisableReason::CostPolicyExceeded {
            detail: format!(
                "disk_footprint_ratio={disk_ratio:.3} exceeds max={:.3}",
                thresholds.max_disk_footprint_ratio
            ),
        });
    }

    let readiness_reduction_pct = ((evidence.baseline_readiness_median_ms
        - evidence.candidate_readiness_median_ms)
        / evidence.baseline_readiness_median_ms)
        * 100.0;
    let peak_heap_reduction_pct = ((evidence.baseline_peak_heap_median_bytes
        - evidence.candidate_peak_heap_median_bytes)
        / evidence.baseline_peak_heap_median_bytes)
        * 100.0;

    if readiness_reduction_pct >= thresholds.min_readiness_wall_reduction_pct
        || peak_heap_reduction_pct >= thresholds.min_peak_heap_reduction_pct
    {
        QualificationDecision::Eligible(evidence.candidate_profile.clone())
    } else {
        disabled(QualificationDisableReason::NoMaterialBenefit {
            readiness_reduction_pct,
            peak_heap_reduction_pct,
        })
    }
}

fn unsupported_environment_detail(evidence: &QualificationEvidence) -> Option<String> {
    if !evidence.platform_supported {
        return Some("platform_not_supported".to_owned());
    }
    if evidence.openusd_pin_rev != OPENUSD_QUALIFIED_PIN_REV {
        return Some(format!(
            "openusd_pin_mismatch: observed={} expected={OPENUSD_QUALIFIED_PIN_REV}",
            evidence.openusd_pin_rev
        ));
    }
    if evidence.recipe_id != BINARY_BACKING_RECIPE_ID {
        return Some(format!(
            "recipe_id_mismatch: observed={} expected={BINARY_BACKING_RECIPE_ID}",
            evidence.recipe_id
        ));
    }
    if evidence.context_id != LAYER_MIRROR_CONTEXT_ID {
        return Some(format!(
            "context_id_mismatch: observed={} expected={LAYER_MIRROR_CONTEXT_ID}",
            evidence.context_id
        ));
    }
    if !evidence.candidate_profile.matches_runtime_environment() {
        return Some("candidate_profile_environment_mismatch".to_owned());
    }
    None
}

fn has_valid_measurement_baselines(evidence: &QualificationEvidence) -> bool {
    evidence.baseline_readiness_median_ms.is_finite()
        && evidence.baseline_readiness_median_ms > 0.0
        && evidence.candidate_readiness_median_ms.is_finite()
        && evidence.candidate_readiness_median_ms >= 0.0
        && evidence.baseline_peak_heap_median_bytes.is_finite()
        && evidence.baseline_peak_heap_median_bytes > 0.0
        && evidence.candidate_peak_heap_median_bytes.is_finite()
        && evidence.candidate_peak_heap_median_bytes >= 0.0
        && evidence.save_usda_median_ms.is_finite()
        && evidence.save_usda_median_ms > 0.0
        && evidence.regen_usdc_median_ms.is_finite()
        && evidence.regen_usdc_median_ms >= 0.0
        && evidence.canonical_usda_total_bytes > 0
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(super) struct DiagnosticOsMemory {
    working_set_bytes: Option<u64>,
    peak_working_set_bytes: Option<u64>,
    diagnostic_only_excluded_from_decision: bool,
}

impl DiagnosticOsMemory {
    #[cfg(windows)]
    fn read() -> Self {
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            cb: u32,
            page_faults: u32,
            peak_ws: usize,
            ws: usize,
            _pad: [usize; 6],
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn K32GetProcessMemoryInfo(p: *mut std::ffi::c_void, c: *mut Counters, cb: u32) -> i32;
        }
        let mut c = Counters {
            cb: u32::try_from(std::mem::size_of::<Counters>()).unwrap_or(0),
            ..Counters::default()
        };
        // SAFETY: `c` is a live writable `PROCESS_MEMORY_COUNTERS` matching `c.cb`, and
        // `GetCurrentProcess` returns the current-process pseudo-handle.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut c, c.cb) };
        Self {
            working_set_bytes: (ok != 0).then(|| u64::try_from(c.ws).ok()).flatten(),
            peak_working_set_bytes: (ok != 0).then(|| u64::try_from(c.peak_ws).ok()).flatten(),
            diagnostic_only_excluded_from_decision: true,
        }
    }

    #[cfg(not(windows))]
    fn read() -> Self {
        Self {
            diagnostic_only_excluded_from_decision: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct OpenTimings {
    pub(super) admitted_canonical_layers: usize,
    pub(super) admitted_visual_layers: usize,
    pub(super) source_capture_ms: f64,
    pub(super) mirror_lookup_ms: f64,
    pub(super) stage_open_ms: f64,
    pub(super) total_activation_ms: f64,
    pub(super) canonical_hierarchy_and_bim_ms: f64,
    pub(super) full_geometry_arrays_ms: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct PathSample {
    repetition: usize,
    scene: String,
    mode: String,
    cache_state: String,
    warm_scene_and_mirrors_ms: f64,
    canonical_usda_total_bytes: u64,
    mirror_disk_total_bytes: u64,
    #[serde(flatten)]
    timings: OpenTimings,
    save_usda_ms: Option<f64>,
    full_closure_save_usda_ms: Option<f64>,
    mirror_regen_only_ms: Option<f64>,
    warm_regen_ms: Option<f64>,
    diagnostic_os_memory: DiagnosticOsMemory,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct DecisionSummary {
    scene: String,
    candidate_mode: String,
    comparable_samples: usize,
    baseline_readiness_median_ms: f64,
    candidate_readiness_median_ms: f64,
    readiness_reduction_pct: f64,
    save_usda_root_median_ms: f64,
    full_closure_save_usda_median_ms: f64,
    mirror_regen_only_median_ms: f64,
    warm_regen_median_ms: f64,
    save_regen_ratio: f64,
    canonical_usda_total_bytes: u64,
    mirror_disk_total_bytes: u64,
    disk_footprint_ratio: f64,
    peak_heap_reduction_pct_assumed_zero_without_in_process_allocator_hook: bool,
    outcome: String,
    disable_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct QualificationReport {
    pub(super) schema: &'static str,
    pub(super) variant_order_policy: &'static str,
    pub(super) openusd_pin_rev: &'static str,
    pub(super) recipe_id: &'static str,
    pub(super) context_id: &'static str,
    pub(super) repetitions: usize,
    pub(super) samples: Vec<PathSample>,
    pub(super) decisions: Vec<DecisionSummary>,
}

pub(super) struct RepMetrics {
    pub(super) readiness_ms: f64,
    pub(super) root_save_ms: f64,
    pub(super) full_closure_save_ms: f64,
    pub(super) mirror_regen_only_ms: f64,
    pub(super) warm_regen_ms: f64,
    pub(super) mirror_disk_bytes: u64,
}

fn median_f64(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(f64::total_cmp);
    if s.is_empty() {
        return 0.0;
    }
    let m = s.len() / 2;
    if s.len() % 2 == 1 {
        s[m]
    } else {
        (s[m - 1] + s[m]) * 0.5
    }
}

pub(super) fn parse_reps_and_out() -> Result<(usize, Option<PathBuf>)> {
    let req = env::var(REQUIRE_OUT_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"));
    let out = env::var(OUT_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if req && out.is_none() {
        bail!("{REQUIRE_OUT_ENV} set without {OUT_ENV}");
    }
    if let Some(p) = &out
        && let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let reps = match env::var(REPS_ENV) {
        Ok(raw) if !raw.trim().is_empty() => {
            let n: usize = raw.trim().parse().context("invalid reps env")?;
            ensure!(n >= 1, "{REPS_ENV} must be >= 1");
            n
        }
        _ => 1,
    };
    Ok((reps, out))
}

fn measure_open(
    f: &ManagedFixture,
    generation: u64,
    q: &BinaryBackingQualification,
    exp: &StageParity,
    dirty: bool,
) -> Result<(LiveStage, OpenTimings)> {
    let before = f.digests()?;
    let t0 = Instant::now();
    let prep = PreparedDocumentSource::capture(&f.scene_path)?;
    let cap_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let t1 = Instant::now();
    let live = f.open(generation, Some(prep), q)?;
    let open_ms = t1.elapsed().as_secs_f64() * 1_000.0;
    let adm_c = live
        .binary_backing_admission()
        .map_or(0, |a| a.canonical.admitted.len());
    let adm_v = live
        .binary_backing_admission()
        .map_or(0, |a| a.visual.admitted.len());

    let t2 = Instant::now();
    let files: HashMap<PathBuf, SharedBuffer> = live
        .opened_source_files()
        .context("files")?
        .into_iter()
        .collect();
    let proof = live.opened_source_proof()?.fingerprint();
    let lkp = LayerMirrorStore::with_qualification(&f.project_root, q.clone())
        .lookup_binary_backing_for_source(&files, &proof)?;
    let lkp_ms = t2.elapsed().as_secs_f64() * 1_000.0;
    if dirty {
        assert!(
            files.values().all(|b| !b.is_mapping()),
            "dirty worktree must not mmap canonical"
        );
        for p in &lkp.report.matched_layers {
            assert!(
                !lkp.backing.layer(p).expect("layer").is_mapped(),
                "dirty mirror must be owned"
            );
        }
    }

    let (parity, hier_ms, geom_ms) = inspect_stage(&live.stage)?;
    assert_eq!(&parity, exp, "parity mismatch");
    assert_eq!(f.digests()?, before, "canonical .usda mutated");
    Ok((
        live,
        OpenTimings {
            admitted_canonical_layers: adm_c,
            admitted_visual_layers: adm_v,
            source_capture_ms: cap_ms,
            mirror_lookup_ms: lkp_ms,
            stage_open_ms: open_ms,
            total_activation_ms: cap_ms + open_ms,
            canonical_hierarchy_and_bim_ms: hier_ms,
            full_geometry_arrays_ms: geom_ms,
        },
    ))
}

fn measure_full_closure_usda_write(layer_paths: &[PathBuf]) -> Result<f64> {
    let mut parsed = Vec::with_capacity(layer_paths.len());
    for path in layer_paths {
        parsed.push(openusd::usda::read_file(path)?);
    }
    let tmp = tempfile::tempdir()?;
    let t0 = Instant::now();
    for (idx, data) in parsed.iter().enumerate() {
        TextWriter::write_to_file(data, tmp.path().join(format!("layer_{idx}.usda")))?;
    }
    Ok(t0.elapsed().as_secs_f64() * 1_000.0)
}

fn measure_isolated_mirror_regen(
    f: &ManagedFixture,
    q: &BinaryBackingQualification,
) -> Result<f64> {
    let layout = ProjectStorageLayout::new(&f.project_root);
    if layout.cache_layer_mirrors_dir().exists() {
        fs::remove_dir_all(layout.cache_layer_mirrors_dir())?;
    }
    let sealed = LiveStage::open_document(&f.scene_path)?;
    let t0 = Instant::now();
    let _prepared = LayerMirrorStore::with_qualification(&f.project_root, q.clone())
        .warm_mirrors_for_sealed_stage(&sealed)?;
    Ok(t0.elapsed().as_secs_f64() * 1_000.0)
}

fn push_sample(
    out: &mut Vec<PathSample>,
    rep: usize,
    kind: SceneKind,
    mode: &str,
    state: &str,
    warm_ms: f64,
    c_bytes: u64,
    m_bytes: u64,
    t: OpenTimings,
    save_metrics: Option<(f64, f64, f64, f64)>,
) {
    out.push(PathSample {
        repetition: rep + 1,
        scene: kind.label().to_owned(),
        mode: mode.to_owned(),
        cache_state: state.to_owned(),
        warm_scene_and_mirrors_ms: warm_ms,
        canonical_usda_total_bytes: c_bytes,
        mirror_disk_total_bytes: m_bytes,
        timings: t,
        save_usda_ms: save_metrics.map(|m| m.0),
        full_closure_save_usda_ms: save_metrics.map(|m| m.1),
        mirror_regen_only_ms: save_metrics.map(|m| m.2),
        warm_regen_ms: save_metrics.map(|m| m.3),
        diagnostic_os_memory: DiagnosticOsMemory::read(),
    });
}

pub(super) fn run_mode_rep(
    base: &ManagedFixture,
    rep: usize,
    mode: &str,
    q: &BinaryBackingQualification,
    exp: &StageParity,
    c_bytes: u64,
    dirty_chk: bool,
    out: &mut Vec<PathSample>,
) -> Result<RepMetrics> {
    let cold_dir = base.clone_canonical(&format!("{mode}_r_{rep}"))?;
    let warm_ms = cold_dir.warm(q)?;
    assert!(
        SceneCacheStore::new(&cold_dir.project_root)
            .load_activation(cold_dir.scene_id)?
            .is_some(),
        "warmed Scene cache must be Ready and loadable for {mode}"
    );
    let disk = cold_dir.mirror_disk_bytes()?;

    let (cold_live, cold_t) = measure_open(&cold_dir, 10 + rep as u64, q, exp, false)?;
    if q.active_profile().is_none() {
        assert_eq!(
            (
                cold_t.admitted_canonical_layers,
                cold_t.admitted_visual_layers,
                disk
            ),
            (0, 0, 0)
        );
    }
    push_sample(
        out, rep, base.kind, mode, "cold", warm_ms, c_bytes, disk, cold_t, None,
    );
    drop(cold_live);

    let (warm_live, warm_t) = measure_open(&cold_dir, 20 + rep as u64, q, exp, false)?;
    let readiness_ms = warm_t.total_activation_ms + warm_t.canonical_hierarchy_and_bim_ms;
    let mut ed = EditorHarness::with_live(&cold_dir, warm_live);
    ed.define_prim(&format!("/SceneRoot/Edit_{rep}"));
    let ts = Instant::now();
    ed.save(&paused_queue(q.clone()))?;
    let root_save_ms = ts.elapsed().as_secs_f64() * 1_000.0;
    drop(ed);

    let full_closure_save_ms = measure_full_closure_usda_write(&cold_dir.layer_paths)?;
    let mirror_regen_only_ms = measure_isolated_mirror_regen(&cold_dir, q)?;
    let warm_regen_ms = cold_dir.warm(q)?;
    push_sample(
        out,
        rep,
        base.kind,
        mode,
        "warm",
        warm_ms,
        c_bytes,
        disk,
        warm_t,
        Some((
            root_save_ms,
            full_closure_save_ms,
            mirror_regen_only_ms,
            warm_regen_ms,
        )),
    );

    if dirty_chk {
        let mut d_exp = exp.clone();
        d_exp.prim_count += 1;
        let (_dl, dt) = measure_open(&cold_dir, 30 + rep as u64, q, &d_exp, true)?;
        let (dc, dm) = (cold_dir.canonical_bytes()?, cold_dir.mirror_disk_bytes()?);
        push_sample(
            out,
            rep,
            base.kind,
            &format!("{mode}_dirty_worktree"),
            "warm",
            warm_regen_ms,
            dc,
            dm,
            dt,
            None,
        );
    }
    Ok(RepMetrics {
        readiness_ms,
        root_save_ms,
        full_closure_save_ms,
        mirror_regen_only_ms,
        warm_regen_ms,
        mirror_disk_bytes: disk,
    })
}

pub(super) fn evaluate_decision(
    kind: SceneKind,
    mode: &str,
    base: &[f64],
    cand: &[f64],
    root_saves: &[f64],
    closure_saves: &[f64],
    mirror_regens: &[f64],
    warm_regens: &[f64],
    c_bytes: u64,
    m_bytes: u64,
    profile: BinaryBackingProfile,
) -> DecisionSummary {
    let (bm, cm) = (median_f64(base), median_f64(cand));
    let (rs_med, cs_med) = (median_f64(root_saves), median_f64(closure_saves));
    let (mr_med, wr_med) = (median_f64(mirror_regens), median_f64(warm_regens));
    let ev = QualificationEvidence {
        openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV.to_owned(),
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        platform_supported: true,
        functional_proofs_complete: true,
        missing_proof_detail: None,
        regression_detail: None,
        comparable_samples: base.len().min(cand.len()),
        baseline_readiness_median_ms: bm,
        candidate_readiness_median_ms: cm,
        baseline_peak_heap_median_bytes: 1.0,
        candidate_peak_heap_median_bytes: 1.0,
        save_usda_median_ms: cs_med,
        regen_usdc_median_ms: mr_med,
        canonical_usda_total_bytes: c_bytes,
        mirror_disk_total_bytes: m_bytes,
        candidate_profile: profile,
    };
    let dec = qualify_binary_backing(
        &ev,
        Some(&QualificationThresholds::owner_approved_defaults()),
    );
    let (outcome, disable_reason) = match &dec {
        QualificationDecision::Eligible(_) => ("eligible".to_owned(), None),
        QualificationDecision::Disabled { reason } => {
            ("disabled".to_owned(), Some(format!("{reason:?}")))
        }
    };
    DecisionSummary {
        scene: kind.label().to_owned(),
        candidate_mode: mode.to_owned(),
        comparable_samples: ev.comparable_samples,
        baseline_readiness_median_ms: bm,
        candidate_readiness_median_ms: cm,
        readiness_reduction_pct: if bm > 0.0 {
            ((bm - cm) / bm) * 100.0
        } else {
            0.0
        },
        save_usda_root_median_ms: rs_med,
        full_closure_save_usda_median_ms: cs_med,
        mirror_regen_only_median_ms: mr_med,
        warm_regen_median_ms: wr_med,
        save_regen_ratio: if cs_med > 0.0 {
            mr_med / cs_med
        } else {
            f64::INFINITY
        },
        canonical_usda_total_bytes: c_bytes,
        mirror_disk_total_bytes: m_bytes,
        disk_footprint_ratio: if c_bytes > 0 {
            m_bytes as f64 / c_bytes as f64
        } else {
            f64::INFINITY
        },
        peak_heap_reduction_pct_assumed_zero_without_in_process_allocator_hook: true,
        outcome,
        disable_reason,
    }
}
