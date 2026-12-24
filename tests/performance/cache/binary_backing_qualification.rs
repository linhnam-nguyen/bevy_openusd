//! Standalone heap-tracked qualification benchmark comparing canonical `.usda`
//! stage opening against digest-verified binary-backed `.usda` stage opening.
//!
//! Measures exact process global-allocator peak and retained heap alongside
//! separated timed phases across identical canonical `.usda` fixtures for three
//! matched variants (`canonical_usda_baseline`, `binary_backed_owned`, and
//! `binary_backed_mapped`). Separate OS working-set counters are recorded for
//! diagnostics only and explicitly excluded from memory decisions.

mod binary_backing_qualification_report;
#[path = "../../integration/usd/source_format_qualification.rs"]
mod source_format_qualification;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, ensure};
use bevy::asset::{AssetApp, AssetPlugin, Assets};
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use bevy::prelude::{App, MinimalPlugins, Mut};
use openusd::ar::SharedBuffer;
use openusd::gf::Vec3f;
use openusd::usd::{InitialLoadSet, Stage};
use openusd::usda;
use openusd::usdc::CrateWriter;
use tempfile::TempDir;
use usd_bevy::authoring::{define_prim, export_stage_string};
use usd_bevy::live::{PreparedDocumentSource, QualifiedBinaryBacking};
use usd_bevy::mesh::mesh_from_usd;
use usd_bevy::read::geom::read_mesh;
use usd_bevy::{LiveStage, PrimEntities, ProjectionSeed, UsdPlugin, project_stage};
use usd_semantic::SemanticConfig;

use binary_backing_qualification_report::{
    ALLOCATOR, BackingVariant, CacheState, FileDigestRecord, FixtureMetadata, FixtureOutcome,
    MEMORY_METHOD_NOTE, OS_PEAK_WORKING_SET_NOTE, PhaseOutcome, ProcessMemoryCounters,
    QualificationReport, REPORT_SCHEMA, SampleCounters, SampleRecord, SampleStatus, SemanticCounts,
    SharedReportState, UNAVAILABLE_DELIVERED_GPU_FRAME, configured_repetitions, environment_info,
    measure_phase, normalized_path_key, prepare_cold_copy, publish_fixture_report_with_lock,
    resolve_output_path, shared_report_state,
};
use source_format_qualification::{
    FixtureKind, LayerFormat, QualifiedFixturePair, build_and_qualify_fixture, collect_prim_paths,
    compare_stage_values, expected_mesh_paths, export_stage_to_format, open_stage,
    qualify_exported_directory, verify_directory_digests,
};

const SKIPPED_BASELINE_QUALIFY: &str =
    "skipped for canonical_usda_baseline (no binary backing constructed)";
const LIVE_EDIT_PROBE_PATH: &str = "/World/LiveEditProbe";
static MEASUREMENT_LOCK: Mutex<()> = Mutex::new(());

struct FixtureSetup {
    pair: QualifiedFixturePair,
    root_rel: String,
    mirror_bytes: BTreeMap<String, Vec<u8>>,
    metadata: FixtureMetadata,
    canonical_usda_root: PathBuf,
    canonical_counts: SemanticCounts,
}

impl FixtureSetup {
    fn build(kind: FixtureKind) -> Result<Self> {
        let pair = build_and_qualify_fixture(kind)?;
        let root_rel = pair.mapping.root_rel(LayerFormat::Usda)?.to_owned();
        let (mirror_bytes, mirror_usdc_total_bytes) = pre_encode_authored_mirrors(&pair)?;
        let mut usda_total_bytes = 0u64;
        let usda_files = pair
            .usda_digests
            .iter()
            .map(|(rel, d)| {
                usda_total_bytes = usda_total_bytes.saturating_add(d.byte_len);
                FileDigestRecord {
                    relative_path: rel.clone(),
                    byte_len: d.byte_len,
                    blake3: d.blake3_hex.clone(),
                }
            })
            .collect();
        let metadata = FixtureMetadata {
            fixture: pair.kind.as_str().to_owned(),
            qualified_load_all_prims: pair.report.load_all.prim_count,
            qualified_load_none_prims: pair.report.load_none.prim_count,
            usda_total_bytes,
            mirror_usdc_total_bytes,
            usda_files,
        };
        let canonical_usda_root = pair.usda_root();
        let stage = open_stage(&canonical_usda_root, InitialLoadSet::LoadAll)?;
        let canonical_counts = measure_semantic_counts(&stage, None)?.1;
        Ok(Self {
            pair,
            root_rel,
            mirror_bytes,
            metadata,
            canonical_usda_root,
            canonical_counts,
        })
    }
}

struct SampleContext<'a> {
    setup: &'a FixtureSetup,
    variant: BackingVariant,
    cache_state: CacheState,
    repetition: usize,
    variant_order_position: usize,
    active_dir: &'a Path,
    active_root: &'a Path,
    mirror_bytes: &'a BTreeMap<String, Vec<u8>>,
}

impl SampleContext<'_> {
    fn label(&self) -> String {
        format!(
            "{}/{}/{}",
            self.setup.pair.kind.as_str(),
            self.variant.as_str(),
            self.cache_state.as_str()
        )
    }
}

enum SampleFailure {
    Invalid(String),
    Unsupported(String),
}

impl From<anyhow::Error> for SampleFailure {
    fn from(err: anyhow::Error) -> Self {
        Self::Invalid(format!("{err:#}"))
    }
}

fn empty_sample_record(
    setup: &FixtureSetup,
    variant: BackingVariant,
    cache_state: CacheState,
    repetition: usize,
    variant_order_position: usize,
    status: SampleStatus,
) -> SampleRecord {
    let eligible = setup.pair.kind.layer_specs().len();
    SampleRecord {
        fixture: setup.pair.kind.as_str().to_owned(),
        variant,
        cache_state,
        repetition,
        variant_order_position,
        status,
        eligible_usda_layers: eligible,
        expected_non_root_layers: eligible.saturating_sub(1),
        os_peak_working_set_eligible_for_decision: false,
        os_peak_working_set_note: OS_PEAK_WORKING_SET_NOTE,
        memory_method: MEMORY_METHOD_NOTE,
        source_total_bytes: setup.metadata.usda_total_bytes,
        mirror_usdc_total_bytes: setup.metadata.mirror_usdc_total_bytes,
        delivered_gpu_first_frame: PhaseOutcome::unavailable(UNAVAILABLE_DELIVERED_GPU_FRAME),
        counters: SampleCounters::default(),
        phases: BTreeMap::new(),
    }
}

fn run_measured<T>(
    record: &mut SampleRecord,
    key: &'static str,
    op: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (value, meas) = measure_phase(op).context(key)?;
    record.phases.insert(key, PhaseOutcome::Measured(meas));
    Ok(value)
}

fn pre_encode_authored_mirrors(
    pair: &QualifiedFixturePair,
) -> Result<(BTreeMap<String, Vec<u8>>, u64)> {
    let (mut mirrors, mut total) = (BTreeMap::new(), 0u64);
    for (_, rel, _) in pair.mapping.layer_pairs() {
        let data = usda::parse(&fs::read_to_string(pair.usda_dir.join(rel))?)?;
        let mut encoded = Vec::new();
        CrateWriter::write(&data, &mut Cursor::new(&mut encoded))?;
        ensure!(encoded.starts_with(openusd::usdc::MAGIC), "bad USDC magic");
        total = total.saturating_add(u64::try_from(encoded.len())?);
        mirrors.insert(rel.to_owned(), encoded);
    }
    Ok((mirrors, total))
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

fn qualify_backing_for_active_dir(
    ctx: &SampleContext<'_>,
    prepared: &PreparedDocumentSource,
) -> Result<QualifiedBinaryBacking> {
    let source_by_key: BTreeMap<PathBuf, &SharedBuffer> = prepared
        .source_files()
        .iter()
        .map(|(p, b)| (normalized_path_key(p), b))
        .collect();
    let mut backing = QualifiedBinaryBacking::new();
    for (_, rel, _) in ctx.setup.pair.mapping.layer_pairs() {
        let layer_path = ctx.active_dir.join(rel);
        let canonical = source_by_key
            .get(&normalized_path_key(&layer_path))
            .with_context(|| format!("prepared source missing {}", layer_path.display()))?;
        let candidate = ctx
            .mirror_bytes
            .get(rel)
            .with_context(|| format!("missing pre-encoded mirror for {rel}"))?;
        backing.qualify_candidate_layer(
            &layer_path,
            canonical.as_ref(),
            SharedBuffer::new(candidate.clone()),
        )?;
        if ctx.variant == BackingVariant::BinaryBackedOwned {
            let layer = backing.layer(&layer_path).context("missing metadata")?;
            ensure!(
                !layer.is_mapped(),
                "owned variant unexpectedly mapped {rel}"
            );
        }
    }
    Ok(backing)
}

fn verify_open_admission_and_identity(
    ctx: &SampleContext<'_>,
    live: &LiveStage,
    record: &mut SampleRecord,
) -> std::result::Result<(), SampleFailure> {
    let expected: BTreeSet<PathBuf> = ctx
        .setup
        .pair
        .mapping
        .layer_pairs()
        .map(|(_, rel, _)| normalized_path_key(&ctx.active_dir.join(rel)))
        .collect();
    if ctx.variant == BackingVariant::CanonicalUsdaBaseline {
        if live.binary_backing_admission().is_some() {
            return Err(SampleFailure::Invalid(
                "admission_check: baseline reported binary backing admission".to_owned(),
            ));
        }
    } else {
        let adm = live.binary_backing_admission().ok_or_else(|| {
            SampleFailure::Invalid(format!(
                "admission_check: {} missing BinaryBackingAdmission",
                ctx.variant.as_str()
            ))
        })?;
        if adm.canonical.admitted != expected
            || !adm.canonical.fallback_reasons.is_empty()
            || adm.visual.admitted != expected
            || !adm.visual.fallback_reasons.is_empty()
        {
            return Err(SampleFailure::Invalid(format!(
                "admission_check: {} mismatch (c={:?}, v={:?})",
                ctx.label(),
                adm.canonical,
                adm.visual
            )));
        }
        let c = &mut record.counters;
        (c.admitted_canonical_layers, c.admitted_visual_layers) =
            (adm.canonical.admitted.len(), adm.visual.admitted.len());
        (c.mapped_canonical_layers, c.mapped_visual_layers) =
            (adm.canonical.mapped.len(), adm.visual.mapped.len());
        if ctx.variant == BackingVariant::BinaryBackedOwned {
            if !adm.canonical.mapped.is_empty() || !adm.visual.mapped.is_empty() {
                return Err(SampleFailure::Invalid(format!(
                    "admission_check: owned variant mapped layers (c={}, v={})",
                    c.mapped_canonical_layers, c.mapped_visual_layers
                )));
            }
        } else {
            let nr = record.expected_non_root_layers;
            let mut expected_nr = expected;
            expected_nr.remove(&normalized_path_key(ctx.active_root));
            if nr == 0 || adm.canonical.mapped != expected_nr || adm.visual.mapped != expected_nr {
                return Err(SampleFailure::Unsupported(format!(
                    "sealed mapped binary backing inactive for non-root .usda layers (c={}/{nr}, v={}/{nr})",
                    c.mapped_canonical_layers, c.mapped_visual_layers
                )));
            }
        }
    }
    if !live.stage.root_layer().identifier().ends_with(".usda")
        || !live
            .opened_root_bytes()
            .is_some_and(|b| b.as_ref().starts_with(b"#usda 1.0"))
    {
        return Err(SampleFailure::Invalid(
            "identity_check: root lost canonical .usda identifier or #usda 1.0 text".to_owned(),
        ));
    }
    Ok(())
}

fn open_and_prove_stage(
    ctx: &SampleContext<'_>,
    record: &mut SampleRecord,
) -> std::result::Result<LiveStage, SampleFailure> {
    let span_baseline = ALLOCATOR.reset_peak();
    let (prepared, cap_meas) = measure_phase(|| PreparedDocumentSource::capture(ctx.active_root))
        .context("source_capture")?;
    let cap_peak = cap_meas.peak_heap_bytes;
    record
        .phases
        .insert("source_capture", PhaseOutcome::Measured(cap_meas));

    let (backing_opt, qualify_peak) = if ctx.variant == BackingVariant::CanonicalUsdaBaseline {
        record.phases.insert(
            "lookup_qualify",
            PhaseOutcome::unavailable(SKIPPED_BASELINE_QUALIFY),
        );
        (None, cap_peak)
    } else {
        let (backing, q_meas) = measure_phase(|| qualify_backing_for_active_dir(ctx, &prepared))
            .context("lookup_qualify")?;
        let peak = q_meas.peak_heap_bytes;
        record
            .phases
            .insert("lookup_qualify", PhaseOutcome::Measured(q_meas));
        (Some(backing), peak)
    };

    let map_root = (ctx.variant == BackingVariant::BinaryBackedMapped).then_some(ctx.active_dir);
    let (live, open_meas) = measure_phase(|| match backing_opt {
        None => LiveStage::open_prepared_document(ctx.active_root, prepared, None),
        Some(b) => LiveStage::open_prepared_document_with_binary_backing(
            ctx.active_root,
            prepared,
            map_root,
            b,
        ),
    })
    .context("stage_open")?;

    let (post_end, post_peak) = ALLOCATOR.snapshot();
    let span_peak = [cap_peak, qualify_peak, open_meas.peak_heap_bytes, post_peak]
        .into_iter()
        .max()
        .unwrap_or(post_peak);
    record.counters.bounded_open_peak_heap_bytes = Some(span_peak.saturating_sub(span_baseline));
    record.counters.stage_open_only_peak_heap_bytes = Some(open_meas.peak_heap_delta_bytes);
    record.counters.retained_live_stage_heap_bytes = Some(
        (i128::from(post_end) - i128::from(span_baseline))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
    );
    record.apply_diagnostic_counters(ProcessMemoryCounters::read());
    record
        .phases
        .insert("stage_open", PhaseOutcome::Measured(open_meas));

    verify_open_admission_and_identity(ctx, &live, record)?;
    let _ = run_measured(record, "source_proof_fingerprint", || {
        Ok(blake3::hash(&serde_json::to_vec(
            &live.opened_source_proof()?.fingerprint(),
        )?))
    })?;
    Ok(live)
}

fn count_traversal_and_types(
    stage: &Stage,
) -> Result<(Vec<openusd::sdf::Path>, Vec<openusd::sdf::Path>, usize)> {
    let prim_paths = collect_prim_paths(stage)?;
    let (mut mesh_paths, mut selections) = (Vec::new(), 0);
    for path in &prim_paths {
        let prim = stage.prim(path.clone())?;
        if prim.type_name()?.is_some_and(|t| t.as_str() == "Mesh") {
            mesh_paths.push(path.clone());
        }
        for name in prim.variant_sets().names()? {
            if prim.variant_sets().get(&name).selection()?.is_some() {
                selections += 1;
            }
        }
    }
    Ok((prim_paths, mesh_paths, selections))
}

fn count_selective_bim_read(
    stage: &Stage,
    prim_paths: &[openusd::sdf::Path],
    cfg: &SemanticConfig,
) -> Result<(usize, usize)> {
    let (mut prims, mut props) = (0, 0);
    for path in prim_paths {
        let n = usd_semantic::extract_metadata(stage, path, cfg)?.1.len();
        prims += usize::from(n > 0);
        props += n;
    }
    Ok((prims, props))
}

fn count_full_geometry_arrays(
    stage: &Stage,
    mesh_paths: &[openusd::sdf::Path],
) -> Result<(usize, usize, usize, usize)> {
    let (mut v, mut f, mut idx, mut nrm) = (0, 0, 0, 0);
    for path in mesh_paths {
        let p = stage.prim(path.clone())?;
        v += p
            .attribute("points")
            .get::<Vec<Vec3f>>()?
            .context("points")?
            .len();
        f += p
            .attribute("faceVertexCounts")
            .get::<Vec<i32>>()?
            .context("faceVertexCounts")?
            .len();
        idx += p
            .attribute("faceVertexIndices")
            .get::<Vec<i32>>()?
            .context("faceVertexIndices")?
            .len();
        nrm += p
            .attribute("normals")
            .get::<Vec<Vec3f>>()?
            .map_or(0, |n| n.len());
    }
    Ok((v, f, idx, nrm))
}

fn maybe_measured<T>(
    record: &mut Option<&mut SampleRecord>,
    key: &'static str,
    op: impl FnOnce() -> Result<T>,
) -> Result<T> {
    match record.as_deref_mut() {
        Some(r) => run_measured(r, key, op),
        None => op(),
    }
}

fn measure_semantic_counts(
    stage: &Stage,
    mut record: Option<&mut SampleRecord>,
) -> Result<(Vec<openusd::sdf::Path>, SemanticCounts)> {
    let (prims, meshes, variant_selection_count) =
        maybe_measured(&mut record, "traversal_and_types", || {
            count_traversal_and_types(stage)
        })?;
    let cfg = SemanticConfig::default();
    let (bim_prim_count, bim_property_count) =
        maybe_measured(&mut record, "selective_bim_read", || {
            count_selective_bim_read(stage, &prims, &cfg)
        })?;
    let (vertex_count, face_count, index_count, normal_count) =
        maybe_measured(&mut record, "full_geometry_arrays", || {
            count_full_geometry_arrays(stage, &meshes)
        })?;
    let counts = SemanticCounts {
        prim_count: prims.len(),
        bim_prim_count,
        bim_property_count,
        mesh_count: meshes.len(),
        vertex_count,
        face_count,
        index_count,
        normal_count,
        variant_selection_count,
    };
    Ok((prims, counts))
}

fn measure_projection_and_readiness(
    live: &LiveStage,
    prim_paths: &[openusd::sdf::Path],
    cfg: &SemanticConfig,
    record: &mut SampleRecord,
) -> Result<()> {
    let required_meshes = expected_mesh_paths(&live.stage).context("expected_mesh_paths")?;
    let project = |app: &mut App| -> Result<usize> {
        let mut map = PrimEntities::default();
        project_stage(app.world_mut(), live, &mut map);
        Ok(map.len())
    };
    let mut unseeded_app = build_headless_app();
    let unseeded = run_measured(record, "headless_projection_unseeded_proxy", || {
        project(&mut unseeded_app)
    })?;
    record.counters.unseeded_projected_entities = Some(unseeded);

    let mut seeded_app = build_headless_app();
    let seeded_mesh_count = run_measured(record, "headless_projection_seed_setup_proxy", || {
        seeded_app
            .world_mut()
            .resource_scope(|world, mut seed: Mut<'_, ProjectionSeed>| {
                world.resource_scope(|_, mut meshes: Mut<'_, Assets<Mesh>>| {
                    for path in &required_meshes {
                        let read = read_mesh(&live.stage, path)?.context("missing mesh")?;
                        let handle = meshes.add(mesh_from_usd(&read));
                        seed.insert_mesh(path.as_str(), handle, read.extent.map(|[a, b]| (a, b)));
                    }
                    Ok(required_meshes.len())
                })
            })
    })?;
    let seeded = run_measured(record, "headless_projection_seeded_proxy", || {
        project(&mut seeded_app)
    })?;
    record.counters.seeded_projected_entities = Some(seeded);
    record.counters.seeded_mesh_count = Some(seeded_mesh_count);
    ensure!(
        unseeded == seeded && unseeded >= required_meshes.len(),
        "projection_entity_mismatch: unseeded={unseeded}, seeded={seeded}"
    );
    let _ = run_measured(record, "canonical_readiness_proxy", || {
        let _proof = live.opened_source_proof()?;
        Ok(count_selective_bim_read(&live.stage, prim_paths, cfg)?.1)
    })?;
    Ok(())
}

fn measure_and_verify_export(
    ctx: &SampleContext<'_>,
    stage: &Stage,
    fmt: LayerFormat,
    key: &'static str,
    record: &mut SampleRecord,
) -> Result<()> {
    let out = TempDir::new().context("create export temp dir")?;
    let map = ctx.setup.pair.mapping.export_map(LayerFormat::Usda, fmt);
    let _ = run_measured(record, key, || {
        export_stage_to_format(stage, &map, out.path(), fmt)
    })?;
    let label = format!("{}_export_{}", ctx.label(), fmt.as_str());
    let _ = qualify_exported_directory(
        &label,
        &ctx.setup.pair.usda_dir,
        out.path(),
        fmt,
        &ctx.setup.pair.mapping,
    )?;
    Ok(())
}

fn measure_live_edit_without_rebuild(live: &LiveStage, record: &mut SampleRecord) -> Result<()> {
    let (id_before, gen_before) = (live.stage_identity(), live.authoring_generation());
    let exported = run_measured(record, "live_edit_without_rebuild", || {
        define_prim(&live.stage, LIVE_EDIT_PROBE_PATH, "Xform")?;
        export_stage_string(&live.stage)
    })?;
    ensure!(
        live.stage_identity() == id_before && live.authoring_generation() > gen_before,
        "live edit triggered stage rebuild or failed to advance authoring generation"
    );
    ensure!(
        exported.starts_with("#usda 1.0")
            && !exported.as_bytes().starts_with(openusd::usdc::MAGIC)
            && exported.contains("def Xform \"LiveEditProbe\""),
        "live edit canonical export missing #usda 1.0 header or DefinePrim"
    );
    let _ = live.stage.prim(LIVE_EDIT_PROBE_PATH)?;
    Ok(())
}

fn run_sample_phases(
    ctx: &SampleContext<'_>,
    record: &mut SampleRecord,
) -> std::result::Result<(), SampleFailure> {
    verify_directory_digests(ctx.active_dir, &ctx.setup.pair.usda_digests)
        .context("active_copy_pre_check")?;
    let live = open_and_prove_stage(ctx, record)?;
    let stage = &live.stage;

    let (prim_paths, semantic) = measure_semantic_counts(stage, Some(record))?;
    record.counters.semantic = Some(semantic);
    measure_projection_and_readiness(&live, &prim_paths, &SemanticConfig::default(), record)?;

    let canonical_ref = open_stage(&ctx.setup.canonical_usda_root, InitialLoadSet::LoadAll)
        .context("actual_stage_qualification")?;
    let usda_map = ctx
        .setup
        .pair
        .mapping
        .export_map(LayerFormat::Usda, LayerFormat::Usda);
    let summary = compare_stage_values(
        stage,
        &canonical_ref,
        InitialLoadSet::LoadAll,
        &ctx.label(),
        &usda_map,
        &usda_map,
    )
    .context("actual_stage_qualification")?;
    if summary != ctx.setup.pair.report.load_all || semantic != ctx.setup.canonical_counts {
        return Err(SampleFailure::Invalid(
            "actual_stage_qualification: composed summary or semantic counts drifted".to_owned(),
        ));
    }
    measure_and_verify_export(ctx, stage, LayerFormat::Usda, "save_usda", record)?;
    measure_and_verify_export(ctx, stage, LayerFormat::Usdc, "regen_usdc", record)?;
    measure_live_edit_without_rebuild(&live, record)?;
    drop(live);
    Ok(())
}

fn run_single_sample(ctx: &SampleContext<'_>) -> SampleRecord {
    let mut rec = empty_sample_record(
        ctx.setup,
        ctx.variant,
        ctx.cache_state,
        ctx.repetition,
        ctx.variant_order_position,
        SampleStatus::Valid,
    );
    if let Err(failure) = run_sample_phases(ctx, &mut rec) {
        rec.status = match failure {
            SampleFailure::Invalid(reason) => SampleStatus::Invalid { reason },
            SampleFailure::Unsupported(reason) => SampleStatus::Unsupported { reason },
        };
    }
    let exp = &ctx.setup.pair.usda_digests;
    let errs: Vec<String> = [
        (ctx.active_dir, "active"),
        (ctx.setup.pair.usda_dir.as_path(), "canonical usda"),
    ]
    .into_iter()
    .filter_map(|(d, lbl)| {
        verify_directory_digests(d, exp)
            .err()
            .map(|e| format!("{lbl} dir mutated: {e:#}"))
    })
    .collect();
    if !errs.is_empty() {
        let joined = errs.join("; ");
        let reason = match &rec.status {
            SampleStatus::Valid => joined,
            SampleStatus::Unsupported { reason } | SampleStatus::Invalid { reason } => {
                format!("{reason}; integrity violation: {joined}")
            }
        };
        rec.status = SampleStatus::Invalid { reason };
    }
    rec
}

fn run_cache_state_sample<C: Fn(&Path) -> Result<TempDir>>(
    setup: &FixtureSetup,
    variant: BackingVariant,
    cache_state: CacheState,
    rep: usize,
    pos: usize,
    cold_copy_fn: &C,
) -> SampleRecord {
    let fail = |s| empty_sample_record(setup, variant, cache_state, rep, pos, s);
    match cache_state {
        CacheState::Warm => {
            let ctx = SampleContext {
                setup,
                variant,
                cache_state,
                repetition: rep,
                variant_order_position: pos,
                active_dir: &setup.pair.usda_dir,
                active_root: &setup.canonical_usda_root,
                mirror_bytes: &setup.mirror_bytes,
            };
            match run_single_sample(&ctx).status {
                SampleStatus::Valid => run_single_sample(&ctx),
                SampleStatus::Unsupported { reason } => fail(SampleStatus::Unsupported { reason }),
                SampleStatus::Invalid { reason } => fail(SampleStatus::Invalid {
                    reason: format!("warmup: {reason}"),
                }),
            }
        }
        CacheState::Cold => match cold_copy_fn(&setup.pair.usda_dir) {
            Ok(dir) => {
                let root = dir.path().join(&setup.root_rel);
                let ctx = SampleContext {
                    setup,
                    variant,
                    cache_state,
                    repetition: rep,
                    variant_order_position: pos,
                    active_dir: dir.path(),
                    active_root: &root,
                    mirror_bytes: &setup.mirror_bytes,
                };
                run_single_sample(&ctx)
            }
            Err(e) => fail(SampleStatus::Invalid {
                reason: format!("cold_copy_prepare: {e:#}"),
            }),
        },
    }
}

fn evaluate_matrix_failures(samples: &mut [SampleRecord]) -> Vec<String> {
    let mut reasons = Vec::new();
    for s in samples.iter_mut() {
        if let SampleStatus::Unsupported { reason } = &s.status
            && matches!(
                s.variant,
                BackingVariant::CanonicalUsdaBaseline | BackingVariant::BinaryBackedOwned
            )
        {
            s.status = SampleStatus::Invalid {
                reason: format!("unexpected unsupported {}: {reason}", s.variant.as_str()),
            };
        }
        if let SampleStatus::Invalid { reason } = &s.status {
            reasons.push(format!(
                "{}/{}/{} rep {}: {reason}",
                s.fixture,
                s.variant.as_str(),
                s.cache_state.as_str(),
                s.repetition
            ));
        }
    }
    for v in [
        BackingVariant::CanonicalUsdaBaseline,
        BackingVariant::BinaryBackedOwned,
    ] {
        for c in CacheState::ALL {
            let has_valid = samples.iter().any(|s| {
                s.variant == v && s.cache_state == c && matches!(s.status, SampleStatus::Valid)
            });
            if !has_valid {
                reasons.push(format!(
                    "required {}/{} has 0 valid",
                    v.as_str(),
                    c.as_str()
                ));
            }
        }
    }
    reasons
}

fn run_fixture_entry<F, C>(
    kind: FixtureKind,
    repetitions: usize,
    explicit_output_path: Option<&Path>,
    report_lock: &Mutex<SharedReportState>,
    expected_fixtures: &[FixtureKind],
    fixture_builder: F,
    cold_copy_fn: C,
) -> Result<QualificationReport>
where
    F: FnOnce(FixtureKind) -> Result<FixtureSetup>,
    C: Fn(&Path) -> Result<TempDir>,
{
    let output_path = resolve_output_path(explicit_output_path)?;
    let environment = environment_info(repetitions);
    let setup = match fixture_builder(kind) {
        Ok(setup) => setup,
        Err(setup_err) => {
            let outcome = FixtureOutcome::QualificationFailed {
                fixture: kind.as_str().to_owned(),
                stage: "fixture_setup".to_owned(),
                reason: format!("{setup_err:#}"),
            };
            if let Err(pub_err) = publish_fixture_report_with_lock(
                report_lock,
                output_path.as_deref(),
                expected_fixtures,
                environment,
                outcome,
                Vec::new(),
            ) {
                return Err(anyhow!(
                    "fixture_setup failed ({setup_err:#}); report persist failed ({pub_err:#})"
                ));
            }
            return Err(setup_err);
        }
    };

    let mut samples = Vec::new();
    for rep in 1..=repetitions {
        for (pos, v) in BackingVariant::rotated(rep).into_iter().enumerate() {
            for c in CacheState::ALL {
                samples.push(run_cache_state_sample(
                    &setup,
                    v,
                    c,
                    rep,
                    pos,
                    &cold_copy_fn,
                ));
            }
        }
    }
    let failure_reasons = evaluate_matrix_failures(&mut samples);
    let passed = failure_reasons.is_empty();
    let report = publish_fixture_report_with_lock(
        report_lock,
        output_path.as_deref(),
        expected_fixtures,
        environment,
        FixtureOutcome::Qualified {
            metadata: setup.metadata,
            passed,
            decision_eligible: passed,
            failure_reasons: failure_reasons.clone(),
        },
        samples,
    )?;
    ensure!(
        passed,
        "qualification matrix failed for {}: {}",
        kind.as_str(),
        failure_reasons.join("; ")
    );
    Ok(report)
}

fn run_fixture_matrix(kind: FixtureKind) {
    let _guard = MEASUREMENT_LOCK
        .lock()
        .expect("measurement mutex poisoned; start a fresh exclusive run");
    let report = run_fixture_entry(
        kind,
        configured_repetitions(),
        None,
        shared_report_state(),
        &[FixtureKind::GeometryHeavy, FixtureKind::SmallComposed],
        FixtureSetup::build,
        prepare_cold_copy,
    )
    .expect("binary backing qualification matrix must pass");
    assert_eq!(report.schema, REPORT_SCHEMA);
    assert!(report.fixture_outcomes[kind.as_str()].is_decision_eligible());
}

#[test]
fn qualifies_geometry_heavy_binary_backing_heap_and_latency() {
    run_fixture_matrix(FixtureKind::GeometryHeavy);
}

#[test]
fn qualifies_small_composed_binary_backing_heap_and_latency() {
    run_fixture_matrix(FixtureKind::SmallComposed);
}

fn assert_persisted_ineligible(path: &Path) -> serde_json::Value {
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(path).expect("read report")).expect("parse report");
    assert_eq!(json["schema"], REPORT_SCHEMA);
    assert_eq!(json["decision_eligible"], false);
    json
}

#[test]
fn corrupt_binary_candidate_fails_qualification_and_preserves_canonical_fallback() {
    let _guard = MEASUREMENT_LOCK.lock().expect("measurement mutex poisoned");
    let setup = FixtureSetup::build(FixtureKind::SmallComposed).expect("build small composed");
    let mut corrupt_magic = setup.mirror_bytes.clone();
    corrupt_magic.insert("root.usda".to_owned(), b"NOT-A-VALID-USDC-FILE".to_vec());
    let base_ctx = SampleContext {
        setup: &setup,
        variant: BackingVariant::BinaryBackedOwned,
        cache_state: CacheState::Cold,
        repetition: 1,
        variant_order_position: 0,
        active_dir: &setup.pair.usda_dir,
        active_root: &setup.canonical_usda_root,
        mirror_bytes: &corrupt_magic,
    };
    let invalid_magic = run_single_sample(&base_ctx);
    let tampered = fs::read_to_string(&setup.canonical_usda_root)
        .expect("read root.usda")
        .replacen("\"North Campus\"", "\"Tampered Campus\"", 1);
    let mut tampered_usdc = Vec::new();
    CrateWriter::write(
        &usda::parse(&tampered).expect("parse tampered"),
        &mut Cursor::new(&mut tampered_usdc),
    )
    .expect("encode tampered");
    let mut tampered_mirrors = setup.mirror_bytes.clone();
    tampered_mirrors.insert("root.usda".to_owned(), tampered_usdc);
    let invalid_semantic = run_single_sample(&SampleContext {
        variant: BackingVariant::BinaryBackedMapped,
        variant_order_position: 1,
        mirror_bytes: &tampered_mirrors,
        ..base_ctx
    });
    let fallback = run_single_sample(&SampleContext {
        variant: BackingVariant::CanonicalUsdaBaseline,
        variant_order_position: 2,
        ..base_ctx
    });

    let dir = TempDir::new().expect("temp report dir");
    let path = dir.path().join("corrupt_report.json");
    publish_fixture_report_with_lock(
        &Mutex::new(SharedReportState::default()),
        Some(&path),
        &[FixtureKind::SmallComposed],
        environment_info(1),
        FixtureOutcome::Qualified {
            metadata: setup.metadata,
            passed: false,
            decision_eligible: false,
            failure_reasons: vec!["corrupt binary candidate rejected at lookup_qualify".to_owned()],
        },
        vec![
            invalid_magic.clone(),
            invalid_semantic.clone(),
            fallback.clone(),
        ],
    )
    .expect("persist corrupt report");
    let _ = assert_persisted_ineligible(&path);
    for s in [&invalid_magic, &invalid_semantic] {
        assert!(
            matches!(&s.status, SampleStatus::Invalid { reason } if reason.contains("lookup_qualify"))
        );
        assert!(!s.phases.contains_key("stage_open") && s.counters.semantic.is_none());
    }
    assert!(matches!(fallback.status, SampleStatus::Valid));
    assert!(
        fallback
            .phases
            .get("live_edit_without_rebuild")
            .and_then(PhaseOutcome::as_measured)
            .is_some()
    );
    verify_directory_digests(&setup.pair.usda_dir, &setup.pair.usda_digests)
        .expect("canonical .usda directory must remain unmodified");
}

#[test]
fn setup_and_prepare_failures_persist_ineligible_report_before_returning_err() {
    let _guard = MEASUREMENT_LOCK.lock().expect("measurement mutex poisoned");
    let temp = TempDir::new().expect("temp report dir");

    let setup_path = temp.path().join("setup_failed_report.json");
    assert!(
        run_fixture_entry(
            FixtureKind::SmallComposed,
            1,
            Some(&setup_path),
            &Mutex::new(SharedReportState::default()),
            &[FixtureKind::SmallComposed],
            |_| Err(anyhow!("simulated fixture setup failure")),
            prepare_cold_copy,
        )
        .is_err()
    );
    let sj = assert_persisted_ineligible(&setup_path);
    assert_eq!(
        sj["fixture_outcomes"]["small_composed"]["outcome"],
        "qualification_failed"
    );
    assert_eq!(
        sj["fixture_outcomes"]["small_composed"]["stage"],
        "fixture_setup"
    );
    assert_eq!(sj["samples"].as_array().map(Vec::len), Some(0));

    let prep_path = temp.path().join("prepare_failed_report.json");
    assert!(
        run_fixture_entry(
            FixtureKind::SmallComposed,
            1,
            Some(&prep_path),
            &Mutex::new(SharedReportState::default()),
            &[FixtureKind::SmallComposed],
            FixtureSetup::build,
            |_| Err(anyhow!("simulated cold copy failure")),
        )
        .is_err()
    );
    let pj = assert_persisted_ineligible(&prep_path);
    assert_eq!(
        pj["fixture_outcomes"]["small_composed"]["decision_eligible"],
        false
    );
    let cold: Vec<_> = pj["samples"]
        .as_array()
        .expect("samples")
        .iter()
        .filter(|e| e["cache_state"] == "cold")
        .collect();
    assert_eq!(cold.len(), 3);
    assert!(cold.iter().all(|e| {
        e["status"]["state"] == "invalid"
            && e["status"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("cold_copy_prepare"))
    }));
}
