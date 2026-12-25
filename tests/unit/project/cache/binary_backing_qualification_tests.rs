#[path = "binary_backing_qualification_harness.rs"]
mod harness;
#[path = "binary_backing_qualification_metrics.rs"]
mod metrics;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use openusd::ar::SharedBuffer;
use project_protocol::{ProjectActivationCommand, ProjectStageTarget};
use tempfile::NamedTempFile;
use usd_bevy::LiveStage;
use usd_bevy::authoring::prim_exists as has_prim;
use usd_bevy::live::{
    BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource, layer_mirror_key,
};
use usd_git::{GitRepository, Repository};
use usd_model::{HashDigest, SnapshotSource};
use usd_semantic::SemanticConfig;
use viewport_protocol::{InitialGpuProjection, ViewportCommand, ViewportEvent};

use harness::{
    EditorHarness, ManagedFixture, SceneKind, StageParity, assert_git_excludes_cache,
    assert_semantic_categories_intact, disabled_qual, eligible_profile, eligible_qual, has_layer,
    inspect_stage, passing_evidence, paused_queue, run_git, write_scene_layers,
};
use metrics::{
    DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES, QualificationDisableReason, QualificationEvidence,
    QualificationReport, QualificationThresholds, REPORT_SCHEMA, evaluate_decision,
    parse_reps_and_out, qualify_binary_backing, run_mode_rep,
};

use super::super::LayerMirrorRecord;
use super::*;
use crate::cache::SceneCacheStore;
use crate::cache::layer_mirror::LayerMirrorStore;
use crate::cache::warming::ProjectCacheWarmQueue;
use crate::document::stages::activation::ProjectStageActivation;
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::regenerate_git_snapshot;
use crate::viewport::rendering::scene::CurrentHierarchyProjection;
use crate::viewport::stage::{
    CachePresentationGate, SceneCachePresentation, StageInfo, StageInstallMode,
    StagePresentationContext, activate_open_stage_with_cache_context_for_generation,
    install_scene_cache_bootstrap_with_presentation_before_stage_open,
};

#[derive(Default)]
struct ModeAccumulator {
    readiness_ms: Vec<f64>,
    root_saves_ms: Vec<f64>,
    closure_saves_ms: Vec<f64>,
    mirror_regens_ms: Vec<f64>,
    warm_regens_ms: Vec<f64>,
    last_disk_bytes: u64,
}

#[test]
fn qualification_policy_evaluates_all_disable_and_eligible_branches() {
    let def = QualificationThresholds::owner_approved_defaults();
    assert!(def.is_valid() && def.min_samples == 7);

    let mut p = eligible_profile(DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES);
    assert!(p.matches_runtime_environment() && p.allows_historical_materialized());
    assert!(!p.admits_layer_size(DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES - 1));
    assert!(p.admits_layer_size(DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES));
    assert!(p.allows_worktree_state(WorktreeState::Clean));
    assert!(p.allows_worktree_state(WorktreeState::Dirty));
    p.allow_dirty_worktree_owned = false;
    p.allow_historical_materialized_owned = false;
    assert!(p.allows_worktree_state(WorktreeState::Clean));
    assert!(!p.allows_worktree_state(WorktreeState::Dirty));
    assert!(!p.allows_historical_materialized());

    let mut mismatched_profile = eligible_profile(0);
    mismatched_profile.openusd_pin_rev = "mismatch";
    let mismatched_qual = BinaryBackingQualification::Eligible(mismatched_profile);
    assert!(mismatched_qual.active_profile().is_none());
    assert!(mismatched_qual.disable_reason().is_none());

    let ev_with = |f: fn(&mut QualificationEvidence)| {
        let mut e = passing_evidence();
        f(&mut e);
        qualify_binary_backing(&e, Some(&def))
    };

    let mut mf = passing_evidence();
    mf.functional_proofs_complete = false;
    mf.missing_proof_detail = Some("semantic parity incomplete".to_owned());
    let r = qualify_binary_backing(&mf, Some(&def));
    assert!(matches!(
        r.disable_reason(),
        Some(QualificationDisableReason::MissingFunctionalProofs { detail })
            if detail.contains("semantic parity")
    ));
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let (mut er, mut eh) = (passing_evidence(), passing_evidence());
        (
            er.baseline_readiness_median_ms,
            eh.baseline_peak_heap_median_bytes,
        ) = (bad, bad);
        assert!(matches!(
            qualify_binary_backing(&er, Some(&def)).disable_reason(),
            Some(QualificationDisableReason::MissingFunctionalProofs { .. })
        ));
        assert!(matches!(
            qualify_binary_backing(&eh, Some(&def)).disable_reason(),
            Some(QualificationDisableReason::MissingFunctionalProofs { .. })
        ));
    }

    let env_cases: [fn(&mut QualificationEvidence); 6] = [
        |e| e.openusd_pin_rev = "deadbeef".to_owned(),
        |e| e.recipe_id = "other".to_owned(),
        |e| e.context_id = "other".to_owned(),
        |e| e.platform_supported = false,
        |e| e.candidate_profile.openusd_pin_rev = "mismatch",
        |e| e.candidate_profile.policy_version = BINARY_BACKING_POLICY_VERSION + 1,
    ];
    for f in env_cases {
        assert!(matches!(
            ev_with(f).disable_reason(),
            Some(QualificationDisableReason::UnsupportedEnvironment { .. })
        ));
    }

    assert!(matches!(
        ev_with(|e| e.regression_detail = Some("mapped dirty".to_owned())).disable_reason(),
        Some(QualificationDisableReason::RegressionDetected { .. })
    ));
    assert!(matches!(
        qualify_binary_backing(&passing_evidence(), None).disable_reason(),
        Some(QualificationDisableReason::MissingApprovedThresholds)
    ));
    for bad in [
        QualificationThresholds {
            min_samples: 0,
            ..def
        },
        QualificationThresholds {
            min_readiness_wall_reduction_pct: -1.0,
            ..def
        },
        QualificationThresholds {
            min_peak_heap_reduction_pct: f64::NAN,
            ..def
        },
        QualificationThresholds {
            max_save_regen_ratio: 0.0,
            ..def
        },
        QualificationThresholds {
            max_disk_footprint_ratio: f64::INFINITY,
            ..def
        },
    ] {
        assert!(!bad.is_valid());
        assert!(matches!(
            qualify_binary_backing(&passing_evidence(), Some(&bad)).disable_reason(),
            Some(QualificationDisableReason::MissingApprovedThresholds)
        ));
    }

    assert!(matches!(
        ev_with(|e| e.comparable_samples = 6).disable_reason(),
        Some(QualificationDisableReason::InsufficientSamples {
            observed: 6,
            required: 7
        })
    ));
    assert!(matches!(
        ev_with(|e| e.regen_usdc_median_ms = 25.0).disable_reason(),
        Some(QualificationDisableReason::CostPolicyExceeded { .. })
    ));
    assert!(matches!(
        ev_with(|e| e.mirror_disk_total_bytes = 180_000).disable_reason(),
        Some(QualificationDisableReason::CostPolicyExceeded { .. })
    ));
    let weak = ev_with(|e| {
        e.candidate_readiness_median_ms = 85.0;
        e.candidate_peak_heap_median_bytes = 900_000.0;
    });
    assert!(matches!(
        weak.disable_reason(),
        Some(QualificationDisableReason::NoMaterialBenefit {
            readiness_reduction_pct: r,
            peak_heap_reduction_pct: h
        }) if *r < 25.0 && *h < 20.0
    ));

    for (cm, ch) in [(70.0, 950_000.0), (95.0, 750_000.0), (70.0, 750_000.0)] {
        let mut ok = passing_evidence();
        (
            ok.candidate_readiness_median_ms,
            ok.candidate_peak_heap_median_bytes,
        ) = (cm, ch);
        let q = qualify_binary_backing(&ok, Some(&def));
        assert!(q.active_profile().is_some() && q.disable_reason().is_none());
    }
}

#[test]
fn active_runtime_qualification_defaults_to_disabled_and_skips_mirrors() -> Result<()> {
    let active = active_binary_backing_qualification();
    assert!(active.active_profile().is_none());
    assert!(matches!(
        active.disable_reason(),
        Some(BinaryBackingDisableReason::Unqualified { .. })
    ));

    let f = ManagedFixture::create("DefaultDisabledPolicy", SceneKind::GeometryHeavy)?;
    let live_w = LiveStage::open_project_document(&f.scene_path, &f.project_root)?;
    let prep = LayerMirrorStore::new(&f.project_root).warm_mirrors_for_sealed_stage(&live_w)?;
    assert_eq!(
        (prep.stats.generated_layers, prep.stats.reused_layers),
        (0, 0)
    );
    assert!(prep.blob_ids.is_empty() && f.mirror_disk_bytes()? == 0);

    let tid = ProjectStageTarget::Scene(f.scene_id);
    let cmd = ProjectActivationCommand::new("def-1".to_owned(), 1, f.project_id, tid.clone());
    let tgt = f
        .service
        .resolve_stage_activation(f.project_id, tid.clone())
        .map_err(|e| anyhow!("{e:?}"))?
        .context("tgt")?;
    let def_live = ProjectStageActivation::open(&cmd, tgt)
        .map_err(|e| anyhow!("{e}"))?
        .into_live_stage();
    assert!(def_live.binary_backing_admission().is_none());
    assert!(has_prim(&def_live.stage, "/SceneRoot/Geometry/Mesh_00"));
    drop(def_live);

    let sized = eligible_qual(DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES);
    let sw = LayerMirrorStore::with_qualification(&f.project_root, sized.clone())
        .warm_mirrors_for_sealed_stage(&live_w)?;
    assert_eq!(sw.stats.generated_layers, 2);
    assert!(sw.stats.skipped_layers >= 1);
    assert!(f.mirror_disk_bytes()? > 0);
    drop(live_w);

    let sl = f.open(2, None, &sized)?;
    let adm = sl.binary_backing_admission().context("admission")?;
    let (rc, gc, dc) = (
        fs::canonicalize(&f.layer_paths[0])?,
        fs::canonicalize(&f.layer_paths[1])?,
        fs::canonicalize(&f.layer_paths[2])?,
    );
    assert!(
        !has_layer(&adm.canonical.admitted, &rc),
        "small root layer must be skipped"
    );
    assert!(has_layer(&adm.canonical.admitted, &gc) && has_layer(&adm.canonical.admitted, &dc));
    assert!(has_layer(&adm.visual.admitted, &gc) && has_layer(&adm.visual.admitted, &dc));
    drop(sl);

    // With real qualified mirrors present on disk, default runtime entry points
    // must still stay disabled and admit zero binary-backed layers.
    let cmd_post_warm =
        ProjectActivationCommand::new("def-post-warm".to_owned(), 3, f.project_id, tid.clone());
    let tgt_post_warm = f
        .service
        .resolve_stage_activation(f.project_id, tid)
        .map_err(|e| anyhow!("{e:?}"))?
        .context("post-warm target")?;
    let post_warm_default_live = ProjectStageActivation::open(&cmd_post_warm, tgt_post_warm)
        .map_err(|e| anyhow!("{e}"))?
        .into_live_stage();
    assert!(
        post_warm_default_live.binary_backing_admission().is_none(),
        "default activation must ignore warmed mirrors on disk while policy is disabled"
    );
    assert!(has_prim(
        &post_warm_default_live.stage,
        "/SceneRoot/Geometry/Mesh_00"
    ));
    drop(post_warm_default_live);

    let prepared = PreparedDocumentSource::capture(&f.scene_path)?;
    let fingerprint = prepared.source_fingerprint()?;
    let default_lookup = LayerMirrorStore::new(&f.project_root)
        .lookup_binary_backing_for_source(prepared.source_files(), &fingerprint)?;
    assert!(
        default_lookup.backing.is_empty() && default_lookup.report.matched_layers.is_empty(),
        "default mirror store lookup must admit zero layers even when mirrors exist on disk"
    );

    let (default_mat_stage, default_mat_report) = LayerMirrorStore::new(&f.project_root)
        .open_materialized_stage(&f.project_root, &f.scene_path)?;
    assert!(
        default_mat_report.matched_layers.is_empty(),
        "default open_materialized_stage must admit zero layers while policy is disabled"
    );
    assert!(has_prim(&default_mat_stage, "/SceneRoot/Geometry/Mesh_00"));
    drop(default_mat_stage);

    let (_eligible_mat_stage, eligible_mat_report) =
        LayerMirrorStore::with_qualification(&f.project_root, sized)
            .open_materialized_stage(&f.project_root, &f.scene_path)?;
    assert_eq!(
        eligible_mat_report.matched_layers.len(),
        2,
        "positive control: eligible store matches the 2 warmed layers on disk"
    );
    Ok(())
}

#[test]
#[ignore = "controlled e2e qualification benchmark; run explicitly with --ignored"]
fn end_to_end_managed_project_qualification_compares_disabled_and_enabled_paths() -> Result<()> {
    let (reps, out_path) = parse_reps_and_out()?;
    let disabled = disabled_qual();
    let (mut samples, mut decisions) = (Vec::new(), Vec::new());

    for kind in [SceneKind::GeometryHeavy, SceneKind::SmallComposed] {
        let base = ManagedFixture::create(&format!("Qual_{}", kind.label()), kind)?;
        let c_bytes = base.canonical_bytes()?;
        let base_live = base.open(1, None, &disabled)?;
        let (exp, _, _) = inspect_stage(&base_live.stage)?;
        drop(base_live);

        let mut variants: Vec<(&str, BinaryBackingQualification, bool)> = vec![
            ("baseline_disabled", disabled.clone(), false),
            (
                "enabled_clean_worktree_size_gated",
                eligible_qual(DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES),
                true,
            ),
        ];
        if kind == SceneKind::SmallComposed {
            variants.push(("enabled_clean_worktree_all_layers", eligible_qual(0), true));
        }

        let mut by_mode: BTreeMap<&str, ModeAccumulator> = BTreeMap::new();
        for rep in 0..reps {
            let start = rep % variants.len();
            for offset in 0..variants.len() {
                let (name, qual, dirty_chk) = &variants[(start + offset) % variants.len()];
                let m = run_mode_rep(
                    &base,
                    rep,
                    name,
                    qual,
                    &exp,
                    c_bytes,
                    *dirty_chk,
                    &mut samples,
                )?;
                let acc = by_mode.entry(*name).or_default();
                acc.readiness_ms.push(m.readiness_ms);
                acc.root_saves_ms.push(m.root_save_ms);
                acc.closure_saves_ms.push(m.full_closure_save_ms);
                acc.mirror_regens_ms.push(m.mirror_regen_only_ms);
                acc.warm_regens_ms.push(m.warm_regen_ms);
                acc.last_disk_bytes = m.mirror_disk_bytes;
            }
        }

        let base_acc = by_mode
            .get("baseline_disabled")
            .context("baseline_disabled samples missing")?;
        for (name, qual, _) in &variants {
            let Some(prof) = qual.active_profile().cloned() else {
                continue;
            };
            let acc = by_mode.get(name).context("candidate samples missing")?;
            decisions.push(evaluate_decision(
                kind,
                name,
                &base_acc.readiness_ms,
                &acc.readiness_ms,
                &acc.root_saves_ms,
                &acc.closure_saves_ms,
                &acc.mirror_regens_ms,
                &acc.warm_regens_ms,
                c_bytes,
                acc.last_disk_bytes,
                prof,
            ));
        }
    }

    assert_eq!(decisions.len(), 3);
    if let Some(path) = out_path {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut tmp = NamedTempFile::new_in(parent)?;
        let report = QualificationReport {
            schema: REPORT_SCHEMA,
            variant_order_policy: "rotated_per_repetition_mod_n",
            openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV,
            recipe_id: BINARY_BACKING_RECIPE_ID,
            context_id: LAYER_MIRROR_CONTEXT_ID,
            repetitions: reps,
            samples,
            decisions,
        };
        tmp.write_all(&serde_json::to_vec_pretty(&report)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path)
            .map_err(|e| anyhow!("persist: {}", e.error))?;
    }
    Ok(())
}

fn verify_activation_mode(
    base: &ManagedFixture,
    label: &str,
    offscreen: bool,
    q: &BinaryBackingQualification,
) -> Result<(Vec<String>, StageParity)> {
    let f = base.clone_canonical(label)?;
    f.warm(q)?;
    if q.active_profile().is_none() {
        assert_eq!(
            f.mirror_disk_bytes()?,
            0,
            "{label}: disabled warm must write zero mirrors"
        );
    } else {
        assert!(
            f.mirror_disk_bytes()? > 0,
            "{label}: eligible warm must persist mirrors"
        );
    }

    let act = SceneCacheStore::new(&f.project_root)
        .load_activation(f.scene_id)?
        .context("warmed scene cache activation must be Ready")?;
    let mut h = EditorHarness::new(offscreen);
    assert!(
        install_scene_cache_bootstrap_with_presentation_before_stage_open(
            h.app.world_mut(),
            &f.project_root,
            &act,
            Some(StagePresentationContext::default()),
        )
    );
    assert!(h.app.world().contains_resource::<SceneCachePresentation>());
    assert!(h.app.world().contains_resource::<CachePresentationGate>());
    assert!(h.app.world().get_non_send::<LiveStage>().is_none());

    let blk = h.send(ViewportCommand::DefinePrim {
        path: "/SceneRoot/ProvisionalBlocked".to_owned(),
        type_name: "Xform".to_owned(),
    });
    assert!(
        matches!(blk, ViewportEvent::CommandRejected { .. }),
        "{label}: provisional must block"
    );
    assert!(h.app.world().get_non_send::<LiveStage>().is_none());

    let live = f.open(7, None, q)?;
    assert_eq!(
        live.binary_backing_admission()
            .is_some_and(|a| !a.canonical.admitted.is_empty()),
        q.active_profile().is_some()
    );
    activate_open_stage_with_cache_context_for_generation(
        h.app.world_mut(),
        f.scene_path.clone(),
        live,
        None,
        Some(act),
        Some(f.project_root.clone()),
        Some(f.scene_id),
        None,
        7,
        StagePresentationContext::default(),
        StageInstallMode::ContinueCacheFirst,
    )
    .map_err(|e| anyhow!("{label}: {e}"))?;
    assert!(!h.app.world().contains_resource::<CachePresentationGate>());

    let gpu = h
        .app
        .world()
        .resource::<StageInfo>()
        .initial_gpu_projection
        .clone();
    if offscreen {
        assert_eq!(gpu, Some(InitialGpuProjection::Pending));
        let gated = h.send(ViewportCommand::DefinePrim {
            path: "/SceneRoot/PendingBlocked".to_owned(),
            type_name: "Xform".to_owned(),
        });
        assert!(matches!(gated, ViewportEvent::CommandRejected { .. }));
        h.app
            .world_mut()
            .resource_mut::<StageInfo>()
            .initial_gpu_projection = Some(InitialGpuProjection::Complete);
    } else {
        assert_eq!(gpu, None);
    }

    let hier: Vec<String> = h
        .app
        .world()
        .resource::<CurrentHierarchyProjection>()
        .snapshot()
        .nodes
        .iter()
        .map(|n| {
            n.anchor
                .as_ref()
                .map_or_else(|| n.id.0.clone(), |a| a.prim_path.clone())
        })
        .collect();
    assert!(!hier.is_empty());
    let (parity, _, _) = inspect_stage(&h.live().stage)?;
    let ids = (h.live().stage_identity(), h.live().session_id());
    h.define_prim("/SceneRoot/CanonicalEditPrim");
    assert_eq!((h.live().stage_identity(), h.live().session_id()), ids);
    h.save(&paused_queue(q.clone()))?;
    let saved = fs::read_to_string(&f.scene_path)?;
    assert!(saved.starts_with("#usda 1.0") && saved.contains("CanonicalEditPrim"));
    Ok((hier, parity))
}

#[test]
fn native_and_remote_provisional_presentation_gates_mutation_until_canonical_readiness()
-> Result<()> {
    let base = ManagedFixture::create("ProvisionalGatingProject", SceneKind::SmallComposed)?;
    let (eligible, disabled) = (eligible_qual(0), disabled_qual());

    let nd = verify_activation_mode(&base, "native_disabled", false, &disabled)?;
    let ne = verify_activation_mode(&base, "native_enabled", false, &eligible)?;
    let rd = verify_activation_mode(&base, "remote_disabled", true, &disabled)?;
    let re = verify_activation_mode(&base, "remote_enabled", true, &eligible)?;
    assert_eq!(nd, ne);
    assert_eq!(rd, re);
    assert_eq!(nd, re);
    Ok(())
}

#[test]
fn repeated_edit_save_concurrency_preserves_all_semantic_categories_and_canonical_usda()
-> Result<()> {
    let f = ManagedFixture::create("RepeatedSaveConcurrency", SceneKind::SmallComposed)?;
    let eligible = eligible_qual(0);
    f.warm(&eligible)?;
    let q = ProjectCacheWarmQueue::new(eligible.clone());

    for cycle in 1..=3u64 {
        let live = f.open(cycle, None, &eligible)?;
        assert!(
            live.binary_backing_admission()
                .is_some_and(|a| a.canonical.admitted.len() == 3 && a.visual.admitted.len() == 3)
        );
        assert_semantic_categories_intact(&live.stage)?;
        for prev in 1..cycle {
            assert!(has_prim(
                &live.stage,
                &format!("/SceneRoot/CycleEdit_{prev}")
            ));
        }

        let mut ed = EditorHarness::with_live(&f, live);
        let ids = (ed.live().stage_identity(), ed.live().session_id());
        let (sp, ip) = (
            format!("/SceneRoot/CycleEdit_{cycle}"),
            format!("/SceneRoot/InFlight_{cycle}"),
        );
        ed.define_prim(&sp);
        assert_eq!((ed.live().stage_identity(), ed.live().session_id()), ids);

        ed.save(&q)?;
        ed.define_prim(&ip);
        assert!(q.wait_for_project_idle(&f.project_root, Duration::from_secs(30)));
        assert_eq!(ed.live().stage_identity(), ids.0);
        assert!(has_prim(&ed.live().stage, &sp) && has_prim(&ed.live().stage, &ip));
        assert!(crate::api::owner_document_is_dirty(ed.app.world()));

        let disk = fs::read_to_string(&f.scene_path)?;
        assert!(disk.starts_with("#usda 1.0") && disk.contains(&format!("CycleEdit_{cycle}")));
        assert!(!disk.contains(&format!("InFlight_{cycle}")));
    }

    q.shutdown_without_waiting();
    let final_live = f.open(10, None, &eligible)?;
    assert_semantic_categories_intact(&final_live.stage)?;
    for c in 1..=3 {
        assert!(has_prim(
            &final_live.stage,
            &format!("/SceneRoot/CycleEdit_{c}")
        ));
    }
    Ok(())
}

#[test]
fn fallback_and_history_invariants_preserve_git_and_canonical_source() -> Result<()> {
    let mut f = ManagedFixture::create("FallbackAndHistory", SceneKind::SmallComposed)?;
    let eligible = eligible_qual(0);
    let repo = Repository::open(&f.project_root)?;
    let v1_rev = repo.head()?.context("HEAD")?.id().clone();
    let main_branch = repo.current_branch()?.context("branch")?;
    f.warm(&eligible)?;
    assert_git_excludes_cache(&f.project_root)?;

    // A. Dirty worktree edit + save + owned-buffer reopen.
    let q = ProjectCacheWarmQueue::new(eligible.clone());
    let mut ed = EditorHarness::with_live(&f, f.open(1, None, &eligible)?);
    ed.define_prim("/SceneRoot/DirtyWorktreePrim");
    ed.save(&q)?;
    assert!(q.wait_for_project_idle(&f.project_root, Duration::from_secs(30)));
    q.shutdown_without_waiting();
    drop(ed);

    assert!(
        Repository::open(&f.project_root)?
            .working_tree_status()?
            .dirty
    );
    assert_git_excludes_cache(&f.project_root)?;
    let dl = f.open(2, None, &eligible)?;
    assert!(has_prim(&dl.stage, "/SceneRoot/DirtyWorktreePrim"));
    let df: HashMap<PathBuf, SharedBuffer> = dl
        .opened_source_files()
        .context("files")?
        .into_iter()
        .collect();
    assert!(df.values().all(|b| !b.is_mapping()));
    let dp = dl.opened_source_proof()?.fingerprint();
    let lkp = LayerMirrorStore::with_qualification(&f.project_root, eligible.clone())
        .lookup_binary_backing_for_source(&df, &dp)?;
    for p in &lkp.report.matched_layers {
        assert!(!lkp.backing.layer(p).expect("layer").is_mapped());
    }
    drop(dl);

    // B. Commit v2; verify historical read-only open_materialized_stage + regenerate_git_snapshot.
    let _v2 = f.commit("Commit v2")?;
    f.warm(&eligible)?;
    let v2_digests = f.digests()?;
    let rel = f.scene_path.strip_prefix(&f.project_root)?.to_path_buf();
    let mat_dir = tempfile::tempdir()?;
    let mat = Repository::open(&f.project_root)?.materialize_revision(&v1_rev, mat_dir.path())?;
    let (hs, hs_report) = LayerMirrorStore::with_qualification(&f.project_root, eligible.clone())
        .open_materialized_stage(&mat.root, &mat.root.join(&rel))?;
    assert_eq!(hs_report.matched_layers.len(), 3);
    assert!(has_prim(&hs, "/SceneRoot/Assembly") && !has_prim(&hs, "/SceneRoot/DirtyWorktreePrim"));
    let rdir = tempfile::tempdir()?;
    let snap = regenerate_git_snapshot(
        &f.project_root,
        &v1_rev,
        rdir.path(),
        &rel,
        SemanticConfig::default(),
    )?;
    assert_eq!(
        snap.source,
        SnapshotSource::GitCommit {
            oid: v1_rev.to_string()
        }
    );
    assert!(
        snap.entities
            .values()
            .all(|e| e.prim_path != "/SceneRoot/DirtyWorktreePrim")
    );
    assert_eq!(f.digests()?, v2_digests);

    // C. Corrupt CAS blob, corrupt mirror JSON, incompatible recipe, unsupported spline layer.
    let layout = ProjectStorageLayout::new(&f.project_root);
    let dc = fs::canonicalize(&f.layer_paths[2])?;
    let dkey = HashDigest::new(layer_mirror_key(
        *blake3::hash(&fs::read(&f.layer_paths[2])?).as_bytes(),
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ));
    let rec_path = layout
        .cache_layer_mirrors_dir()
        .join(format!("{}.json", dkey.to_hex()));
    let orig_rec_bytes = fs::read(&rec_path)?;
    let orig_rec: LayerMirrorRecord = serde_json::from_slice(&orig_rec_bytes)?;
    let blob_path = layout
        .shared_cache_objects_dir()
        .join(&orig_rec.blob_id.0[..2])
        .join(format!("{}.blob", orig_rec.blob_id.0));
    let orig_blob_bytes = fs::read(&blob_path)?;

    fs::write(&blob_path, b"corrupt-blob")?;
    let cl = f.open(3, None, &eligible)?;
    assert!(has_prim(&cl.stage, "/SceneRoot/DetailNode/GlazingPanel"));
    assert!(
        !cl.binary_backing_admission()
            .is_some_and(|a| has_layer(&a.canonical.admitted, &dc))
    );
    drop(cl);
    fs::write(&blob_path, &orig_blob_bytes)?;

    fs::write(&rec_path, b"{corrupt-json")?;
    assert!(has_prim(
        &f.open(4, None, &eligible)?.stage,
        "/SceneRoot/DetailNode/GlazingPanel"
    ));

    let mut incompat = orig_rec.clone();
    incompat.recipe_id = "legacy-unsupported-recipe".to_owned();
    incompat.integrity = incompat.compute_integrity()?;
    fs::write(&rec_path, serde_json::to_vec_pretty(&incompat)?)?;
    assert!(has_prim(
        &f.open(5, None, &eligible)?.stage,
        "/SceneRoot/DetailNode/GlazingPanel"
    ));
    fs::write(&rec_path, &orig_rec_bytes)?;

    let spline_path = f
        .scene_path
        .parent()
        .context("dir")?
        .join("unsupported_spline.usda");
    fs::write(
        &spline_path,
        b"#usda 1.0\n(\n    defaultPrim = \"SplineRoot\"\n)\n\ndef Xform \"SplineRoot\"\n{\n    float s.spline = {\n        1: 2,\n    }\n}\n",
    )?;
    let sc = fs::canonicalize(&spline_path)?;
    let v2_root = fs::read(&f.scene_path)?;
    write_scene_layers(
        &f.scene_path,
        f.scene_id,
        f.kind,
        "    def Xform \"SplineRef\" (prepend references = @./unsupported_spline.usda@) {}\n",
    )?;
    f.warm(&eligible)?;
    let sl = f.open(6, None, &eligible)?;
    assert!(has_prim(&sl.stage, "/SceneRoot/SplineRef"));
    let sa = sl.binary_backing_admission().context("sibling admission")?;
    assert!(!has_layer(&sa.canonical.admitted, &sc) && has_layer(&sa.canonical.admitted, &dc));
    drop(sl);
    fs::remove_file(&spline_path)?;
    fs::write(&f.scene_path, &v2_root)?;
    f.warm(&eligible)?;

    // D. Branch switch (main <-> feature).
    run_git(&f.project_root, &["branch", "feature"]);
    f.service
        .switch_branch(f.project_id, "feature")
        .map_err(|e| anyhow!("{e:?}"))?;
    assert!(f.service.wait_for_cache_idle(&f.project_root));
    write_scene_layers(
        &f.scene_path,
        f.scene_id,
        f.kind,
        "    def Xform \"FeatureBranchPrim\" {}\n",
    )?;
    f.commit("Feature branch")?;
    f.warm(&eligible)?;
    assert!(has_prim(
        &f.open(7, None, &eligible)?.stage,
        "/SceneRoot/FeatureBranchPrim"
    ));

    f.service
        .switch_branch(f.project_id, &main_branch)
        .map_err(|e| anyhow!("{e:?}"))?;
    assert!(f.service.wait_for_cache_idle(&f.project_root));
    let ml = f.open(8, None, &eligible)?;
    assert!(
        has_prim(&ml.stage, "/SceneRoot/DirtyWorktreePrim")
            && !has_prim(&ml.stage, "/SceneRoot/FeatureBranchPrim")
    );
    drop(ml);

    // E. External on-disk edit rejects stale prepared source and stale mirror.
    let stale = PreparedDocumentSource::capture(&f.scene_path)?;
    let rc = fs::canonicalize(&f.scene_path)?;
    write_scene_layers(
        &f.scene_path,
        f.scene_id,
        f.kind,
        "    def Xform \"ExternalDirectEditPrim\" {}\n",
    )?;
    let el = f.open(9, Some(stale), &eligible)?;
    assert!(has_prim(&el.stage, "/SceneRoot/ExternalDirectEditPrim"));
    assert!(
        !el.binary_backing_admission()
            .is_some_and(|a| has_layer(&a.canonical.admitted, &rc))
    );
    assert_git_excludes_cache(&f.project_root)?;
    Ok(())
}
