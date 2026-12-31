//! Deterministic derived semantic index extraction over authored USD layers
//! and composed stage occurrences.

mod authored;
mod authored_edges;
mod composed;
mod engineering;
mod incremental;
mod profile_reconcile;
mod signature;
mod value;
mod value_json;

pub use incremental::{IncrementalDerivedOutcome, try_update_derived_index_for_transforms};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path as FsPath, PathBuf};

use anyhow::{Context, Result};
use openusd::sdf::{FieldKey, LayerHandle, Path as SdfPath};
use openusd::usd::{PrimPredicate, Stage};
use openusd::vt::Value;
use usd_model::{
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    HashDigest, RuntimeOccurrenceRef, SemanticIndexProvenance, SourceDocumentScope,
    StageUnitContext,
};

use crate::config::SemanticConfig;
use crate::derived::composed::ComposedPassContext;
use crate::derived::engineering::EngineeringPassContext;
use crate::derived::signature::DerivedIndexSections;
use crate::derived::value::{decode_f64_value, decode_text_value};
use crate::profile::ValidatedEngineeringProfile;

const DEFAULT_METERS_PER_UNIT: f64 = 0.01;
const DEFAULT_UP_AXIS: &str = "Y";
const EMPTY_REVISION_SOURCE_PROOF_DOMAIN: &[u8] = b"USDHub empty revision baseline v1\0";
const ANONYMOUS_LAYER_PREFIX: &str = "anon:";
pub(super) const PLACEHOLDER_DIGEST: HashDigest = HashDigest::new([0; HashDigest::BYTE_LEN]);

/// Revision, provenance, profile, scoping, and runtime mapping inputs for
/// derived semantic index extraction.
#[derive(Clone, Debug)]
pub struct DerivedExtractionInput<'a> {
    pub source_scope: SourceDocumentScope,
    pub source_proof_hash: HashDigest,
    pub revision_id: String,
    pub is_dirty_working: bool,
    pub profile: Option<&'a ValidatedEngineeringProfile>,
    pub prior_profile_hash: Option<HashDigest>,
    pub logical_root_dir: Option<PathBuf>,
    pub layer_source_scopes: BTreeMap<String, SourceDocumentScope>,
    pub placement_prefix: Vec<String>,
    pub scene_member_paths: Vec<(String, String)>,
    pub runtime_occurrence_bindings: BTreeMap<String, Vec<RuntimeOccurrenceRef>>,
}

impl DerivedExtractionInput<'_> {
    pub(super) fn scope_for_layer(&self, logical_layer_id: &str) -> &SourceDocumentScope {
        self.layer_source_scopes
            .get(logical_layer_id)
            .unwrap_or(&self.source_scope)
    }
}

/// Computes the exact expected [`SemanticIndexProvenance`] for an extraction
/// input and configuration without executing stage traversal.
#[must_use]
pub fn compute_derived_provenance(
    input: &DerivedExtractionInput<'_>,
    config: &SemanticConfig,
) -> SemanticIndexProvenance {
    SemanticIndexProvenance {
        source_proof_hash: input.source_proof_hash,
        revision_id: input.revision_id.clone(),
        is_dirty_working: input.is_dirty_working,
        profile_id: input
            .profile
            .map(|profile| profile.profile().profile_id.clone()),
        profile_version: input
            .profile
            .map(|profile| profile.profile().profile_version.clone()),
        profile_hash: input.profile.map(ValidatedEngineeringProfile::profile_hash),
        config_hash: config.hash(),
        extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
        schema_version: DERIVED_INDEX_SCHEMA_VERSION,
    }
}

/// Constructs a deterministic empty [`DerivedSemanticIndex`] for empty
/// comparison baselines or projects whose root is empty.
///
/// Aligns stage units with `stage_units` when supplied (typically from the
/// opposite comparison side), otherwise defaults to `(0.01, "Y")`.
#[must_use]
pub fn build_empty_derived_index(
    revision_id: String,
    is_dirty_working: bool,
    profile: Option<&ValidatedEngineeringProfile>,
    config: &SemanticConfig,
    stage_units: Option<&StageUnitContext>,
) -> DerivedSemanticIndex {
    let source_proof_hash =
        HashDigest::new(*blake3::hash(EMPTY_REVISION_SOURCE_PROOF_DOMAIN).as_bytes());
    let provenance = SemanticIndexProvenance {
        source_proof_hash,
        revision_id,
        is_dirty_working,
        profile_id: profile.map(|matched| matched.profile().profile_id.clone()),
        profile_version: profile.map(|matched| matched.profile().profile_version.clone()),
        profile_hash: profile.map(ValidatedEngineeringProfile::profile_hash),
        config_hash: config.hash(),
        extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
        schema_version: DERIVED_INDEX_SCHEMA_VERSION,
    };
    let stage_units = stage_units.cloned().unwrap_or_else(|| StageUnitContext {
        meters_per_unit: DEFAULT_METERS_PER_UNIT,
        up_axis: DEFAULT_UP_AXIS.to_owned(),
        time_codes_per_second: None,
        frames_per_second: None,
        start_time_code: None,
        end_time_code: None,
    });

    let mut technical_specs = BTreeMap::new();
    let mut engineering_entities = BTreeMap::new();
    let mut engineering_types = BTreeMap::new();
    let mut physical_occurrences = BTreeMap::new();
    let dependencies = Vec::new();
    let diagnostics = Vec::new();
    let migration_entries = Vec::new();

    let index_id = signature::finalize_derived_signatures(&mut DerivedIndexSections {
        provenance: &provenance,
        stage_units: &stage_units,
        technical_specs: &mut technical_specs,
        engineering_entities: &mut engineering_entities,
        engineering_types: &mut engineering_types,
        physical_occurrences: &mut physical_occurrences,
        dependencies: &dependencies,
        diagnostics: &diagnostics,
        migration_entries: &migration_entries,
        prior_profile_hash: None,
    });

    DerivedSemanticIndex {
        index_id,
        provenance,
        stage_units,
        technical_specs,
        engineering_entities,
        engineering_types,
        physical_occurrences,
        dependencies,
        diagnostics,
        migration_entries,
        prior_profile_hash: None,
    }
}

/// Normalizes a filesystem path into a deterministic, portable POSIX path
/// anchored to `logical_root_dir` or `root_anchor_dir`.
///
/// When `path` lies within `logical_root_dir`, returns its POSIX path relative
/// to `logical_root_dir`. Otherwise, when `root_anchor_dir` shares a lexical
/// root (including Windows drive letters and UNC shares), returns a relative
/// POSIX path using `..` segments when needed; falls back to the normalized
/// POSIX representation of `path`.
#[must_use]
pub fn normalize_portable_relative_path(
    path: &FsPath,
    logical_root_dir: Option<&FsPath>,
    root_anchor_dir: Option<&FsPath>,
) -> String {
    let target = parse_canonical_or_lexical_posix(path);
    if let Some(relative) = try_relative_posix(&target, logical_root_dir, root_anchor_dir) {
        return relative;
    }
    target.to_posix_string()
}

/// Normalizes a USD layer handle into a deterministic, portable POSIX logical
/// layer identifier anchored to `logical_root_dir` or `root_anchor_dir`.
///
/// Anonymous layers normalize to deterministic `anon:<tag>` identifiers with
/// ephemeral process counters removed. File-backed layers resolve relative to
/// `logical_root_dir` when contained within it, otherwise relative (including
/// lexical `../` traversal across shared roots) to `root_anchor_dir`.
#[must_use]
pub fn normalize_layer_logical_id(
    layer: &LayerHandle,
    is_root: bool,
    logical_root_dir: Option<&FsPath>,
    root_anchor_dir: Option<&FsPath>,
) -> String {
    if layer.is_anonymous() {
        return normalize_anonymous_identifier(layer.identifier());
    }
    let raw = layer.resolved_path().unwrap_or_else(|| layer.identifier());
    let target = parse_canonical_or_lexical_posix(FsPath::new(raw));

    if let Some(relative) = try_relative_posix(&target, logical_root_dir, root_anchor_dir) {
        return relative;
    }

    if is_root
        && let Some(file_name) = target.segments.last()
        && !file_name.is_empty()
    {
        return file_name.clone();
    }

    let fallback = target.to_posix_string();
    if fallback.is_empty() {
        "layer".to_owned()
    } else {
        fallback
    }
}

fn try_relative_posix(
    target: &ParsedPosixPath,
    logical_root_dir: Option<&FsPath>,
    root_anchor_dir: Option<&FsPath>,
) -> Option<String> {
    if let Some(root_dir) = logical_root_dir {
        let root_parsed = parse_canonical_or_lexical_posix(root_dir);
        if let Some(relative) = strip_dir_prefix_posix(&root_parsed, target) {
            return Some(relative);
        }
    }

    if let Some(anchor_dir) = root_anchor_dir {
        let anchor_parsed = parse_canonical_or_lexical_posix(anchor_dir);
        if let Some(relative) = strip_dir_prefix_posix(&anchor_parsed, target) {
            return Some(relative);
        }
        if let Some(relative) = lexical_relative_posix(&anchor_parsed, target) {
            return Some(relative);
        }
    }

    None
}

/// Extracts a deterministic [`DerivedSemanticIndex`] from `stage` across all
/// participating authored layers and composed physical occurrences.
///
/// # Errors
///
/// Returns an error when stage traversal, layer access, transform evaluation,
/// or scoped key validation fails.
pub fn extract_derived_index(
    stage: &Stage,
    input: &DerivedExtractionInput<'_>,
    config: &SemanticConfig,
) -> Result<DerivedSemanticIndex> {
    let provenance = compute_derived_provenance(input, config);
    let stage_units = extract_stage_unit_context(stage)?;

    let mut traversed_paths = Vec::new();
    stage
        .traverse(PrimPredicate::DEFAULT.with_instance_proxies(true), |path| {
            traversed_paths.push(path.clone());
        })
        .context("traversing composed OpenUSD stage for derived semantic index")?;
    traversed_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));

    let layers =
        collect_participating_layers(stage, &traversed_paths, input.logical_root_dir.as_deref())?;

    let mut authored = authored::extract_authored_layers(&layers, input, config)?;
    let mut dependencies = std::mem::take(&mut authored.dependencies);
    let mut diagnostics = std::mem::take(&mut authored.diagnostics);
    let mut migration_entries = std::mem::take(&mut authored.migration_entries);

    let engineering_ctx = EngineeringPassContext {
        stage,
        layers: &layers,
        traversed_paths: &traversed_paths,
        authored: &authored,
        input,
        config,
    };
    let mut engineering = engineering::extract_engineering_records(
        &engineering_ctx,
        &mut dependencies,
        &mut diagnostics,
    )?;

    let composed_ctx = ComposedPassContext {
        stage,
        layers: &layers,
        traversed_paths: &traversed_paths,
        authored: &authored,
        engineering: &engineering,
        input,
        config,
    };
    let mut physical_occurrences =
        composed::extract_physical_occurrences(&composed_ctx, &mut dependencies, &mut diagnostics)?;

    dependencies.sort();
    dependencies.dedup();
    diagnostics.sort();
    diagnostics.dedup();
    migration_entries.sort();
    migration_entries.dedup();

    let mut sections = DerivedIndexSections {
        provenance: &provenance,
        stage_units: &stage_units,
        technical_specs: &mut authored.technical_specs,
        engineering_entities: &mut engineering.engineering_entities,
        engineering_types: &mut engineering.engineering_types,
        physical_occurrences: &mut physical_occurrences,
        dependencies: &dependencies,
        diagnostics: &diagnostics,
        migration_entries: &migration_entries,
        prior_profile_hash: input.prior_profile_hash,
    };
    let index_id = signature::finalize_derived_signatures(&mut sections);

    Ok(DerivedSemanticIndex {
        index_id,
        provenance,
        stage_units,
        technical_specs: authored.technical_specs,
        engineering_entities: engineering.engineering_entities,
        engineering_types: engineering.engineering_types,
        physical_occurrences,
        dependencies,
        diagnostics,
        migration_entries,
        prior_profile_hash: input.prior_profile_hash,
    })
}

pub(super) struct ParticipatingLayer {
    pub(super) logical_id: String,
    pub(super) handle: LayerHandle,
}

pub(super) struct ParticipatingLayers {
    ordered: Vec<ParticipatingLayer>,
    logical_id_by_raw: BTreeMap<String, String>,
}

impl ParticipatingLayers {
    pub(super) fn iter(&self) -> impl Iterator<Item = &ParticipatingLayer> {
        self.ordered.iter()
    }

    pub(super) fn logical_id_for(&self, raw_identifier: &str) -> Option<&str> {
        self.logical_id_by_raw
            .get(raw_identifier)
            .map(String::as_str)
    }

    pub(super) fn handle_for_logical_id(&self, logical_id: &str) -> Option<&LayerHandle> {
        self.ordered
            .iter()
            .find(|layer| layer.logical_id == logical_id)
            .map(|layer| &layer.handle)
    }
}

fn collect_participating_layers(
    stage: &Stage,
    traversed_paths: &[SdfPath],
    logical_root_dir: Option<&FsPath>,
) -> Result<ParticipatingLayers> {
    let root_layer = stage.root_layer();
    let mut handles_by_raw: BTreeMap<String, LayerHandle> = BTreeMap::new();
    let mut register = |handle: LayerHandle| {
        let raw = handle.identifier().to_owned();
        handles_by_raw.entry(raw).or_insert(handle);
    };

    register(root_layer.clone());

    for identifier in stage.layer_stack() {
        if let Some(handle) = stage
            .layer(&identifier)
            .with_context(|| format!("resolving layer stack entry '{identifier}'"))?
        {
            register(handle);
        }
    }

    for identifier in stage.layer_identifiers() {
        if let Some(handle) = stage
            .layer(&identifier)
            .with_context(|| format!("resolving stage layer '{identifier}'"))?
        {
            register(handle);
        }
    }

    for path in traversed_paths {
        let prim = stage.prim(path.clone()).with_context(|| {
            format!("opening prim '{}' for prim_stack inspection", path.as_str())
        })?;
        for site in prim
            .prim_stack()
            .with_context(|| format!("reading prim_stack for '{}'", path.as_str()))?
        {
            register(site.layer);
        }
    }

    let mut pending: Vec<LayerHandle> = handles_by_raw.values().cloned().collect();
    while let Some(layer) = pending.pop() {
        let sublayers = read_sublayer_identifiers(&layer)?;
        for sublayer in sublayers {
            let resolved = layer
                .absolute_path(&sublayer)
                .unwrap_or_else(|_| sublayer.clone());
            let found = stage
                .layer(&resolved)
                .ok()
                .flatten()
                .or_else(|| stage.layer(&sublayer).ok().flatten());
            if let Some(handle) = found {
                let raw = handle.identifier().to_owned();
                if let std::collections::btree_map::Entry::Vacant(slot) = handles_by_raw.entry(raw)
                {
                    slot.insert(handle.clone());
                    pending.push(handle);
                }
            }
        }
    }

    let root_raw = root_layer.identifier().to_owned();
    let root_anchor_dir = root_anchor_directory(&root_layer);

    let mut candidates: Vec<(String, String, LayerHandle)> = handles_by_raw
        .into_iter()
        .map(|(raw, handle)| {
            let base_id = normalize_layer_logical_id(
                &handle,
                raw == root_raw,
                logical_root_dir,
                root_anchor_dir.as_deref(),
            );
            (base_id, raw, handle)
        })
        .collect();

    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    let mut used_ids: BTreeSet<String> = BTreeSet::new();
    let mut logical_id_by_raw: BTreeMap<String, String> = BTreeMap::new();
    let mut ordered: Vec<ParticipatingLayer> = Vec::with_capacity(candidates.len());

    for (base_id, raw, handle) in candidates {
        let logical_id = disambiguate_layer_id(&base_id, &mut used_ids);
        logical_id_by_raw.insert(raw, logical_id.clone());
        ordered.push(ParticipatingLayer { logical_id, handle });
    }

    ordered.sort_by(|left, right| left.logical_id.cmp(&right.logical_id));

    Ok(ParticipatingLayers {
        ordered,
        logical_id_by_raw,
    })
}

fn read_sublayer_identifiers(layer: &LayerHandle) -> Result<Vec<String>> {
    let guard = layer
        .try_borrow()
        .with_context(|| format!("borrowing layer '{}'", layer.identifier()))?;
    let Some(value) = guard
        .data()
        .try_field(&SdfPath::abs_root(), FieldKey::SubLayers.as_str())
        .with_context(|| format!("reading subLayers on '{}'", layer.identifier()))?
    else {
        return Ok(Vec::new());
    };
    Ok(match value.as_ref() {
        Value::StringVec(items) => items.clone(),
        Value::StringListOp(op) => op.flatten(),
        Value::AssetPathVec(items) => items.iter().map(|item| item.as_str().to_owned()).collect(),
        _ => Vec::new(),
    })
}

fn root_anchor_directory(root_layer: &LayerHandle) -> Option<PathBuf> {
    if root_layer.is_anonymous() {
        return None;
    }
    let raw = root_layer
        .resolved_path()
        .unwrap_or_else(|| root_layer.identifier());
    let parsed = parse_canonical_or_lexical_posix(FsPath::new(raw));
    if parsed.segments.is_empty() {
        return None;
    }
    let parent = ParsedPosixPath {
        root: parsed.root,
        segments: parsed.segments[..parsed.segments.len() - 1].to_vec(),
    };
    let parent_str = parent.to_posix_string();
    (!parent_str.is_empty()).then(|| PathBuf::from(parent_str))
}

fn parse_canonical_or_lexical_posix(path: &FsPath) -> ParsedPosixPath {
    match std::fs::canonicalize(path) {
        Ok(canonical) => ParsedPosixPath::parse(&canonical.to_string_lossy()),
        Err(_) => ParsedPosixPath::parse(&path.to_string_lossy()),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PosixRoot {
    WindowsDrive(char),
    Unc,
    UnixRoot,
    Relative,
}

#[derive(Clone, Debug)]
struct ParsedPosixPath {
    root: PosixRoot,
    segments: Vec<String>,
}

impl ParsedPosixPath {
    fn parse(raw: &str) -> Self {
        let mut normalized = raw.replace('\\', "/");
        if normalized
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("//?/UNC/"))
        {
            normalized = format!("//{}", &normalized[8..]);
        } else if let Some(extended) = normalized.strip_prefix("//?/") {
            normalized = extended.to_owned();
        }

        let bytes = normalized.as_bytes();
        let (root, remainder) =
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                let drive = (bytes[0] as char).to_ascii_uppercase();
                let rest = normalized[2..].trim_start_matches('/');
                (PosixRoot::WindowsDrive(drive), rest)
            } else if let Some(rest) = normalized.strip_prefix("//")
                && !rest.is_empty()
                && !rest.starts_with('/')
            {
                (PosixRoot::Unc, rest)
            } else if let Some(rest) = normalized.strip_prefix('/') {
                (PosixRoot::UnixRoot, rest)
            } else {
                (PosixRoot::Relative, normalized.as_str())
            };

        let is_rooted = root != PosixRoot::Relative;
        let mut segments: Vec<String> = Vec::new();
        for segment in remainder.split('/') {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                if let Some(last) = segments.last()
                    && last != ".."
                {
                    segments.pop();
                } else if !is_rooted {
                    segments.push("..".to_owned());
                }
            } else {
                segments.push(segment.to_owned());
            }
        }

        Self { root, segments }
    }

    fn is_case_insensitive(&self) -> bool {
        matches!(self.root, PosixRoot::WindowsDrive(_) | PosixRoot::Unc)
    }

    fn to_posix_string(&self) -> String {
        let body = self.segments.join("/");
        match self.root {
            PosixRoot::WindowsDrive(drive) => {
                if body.is_empty() {
                    format!("{drive}:/")
                } else {
                    format!("{drive}:/{body}")
                }
            }
            PosixRoot::Unc => format!("//{body}"),
            PosixRoot::UnixRoot => format!("/{body}"),
            PosixRoot::Relative => body,
        }
    }
}

fn segments_match(left: &str, right: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn strip_dir_prefix_posix(base: &ParsedPosixPath, target: &ParsedPosixPath) -> Option<String> {
    if base.root != target.root || target.segments.len() <= base.segments.len() {
        return None;
    }
    let case_insensitive = base.is_case_insensitive();
    for (b_seg, t_seg) in base.segments.iter().zip(&target.segments) {
        if !segments_match(b_seg, t_seg, case_insensitive) {
            return None;
        }
    }
    let rel = target.segments[base.segments.len()..].join("/");
    (!rel.is_empty()).then_some(rel)
}

fn lexical_relative_posix(base: &ParsedPosixPath, target: &ParsedPosixPath) -> Option<String> {
    if base.root != target.root {
        return None;
    }
    let case_insensitive = base.is_case_insensitive();
    let common = base
        .segments
        .iter()
        .zip(&target.segments)
        .take_while(|(left, right)| segments_match(left, right, case_insensitive))
        .count();
    if base.root == PosixRoot::Unc && common < 2 {
        return None;
    }

    let mut out: Vec<&str> = Vec::with_capacity(
        base.segments.len().saturating_sub(common) + target.segments.len().saturating_sub(common),
    );
    out.extend(std::iter::repeat_n(
        "..",
        base.segments.len().saturating_sub(common),
    ));
    for segment in &target.segments[common..] {
        out.push(segment.as_str());
    }
    let rel = out.join("/");
    (!rel.is_empty()).then_some(rel)
}

fn normalize_anonymous_identifier(identifier: &str) -> String {
    if let Some(rest) = identifier.strip_prefix(ANONYMOUS_LAYER_PREFIX)
        && let Some((counter, tag)) = rest.split_once(':')
        && !counter.is_empty()
        && counter.bytes().all(|byte| byte.is_ascii_digit())
    {
        let normalized_tag = ParsedPosixPath::parse(tag).to_posix_string();
        if normalized_tag.is_empty() {
            return "anon:root".to_owned();
        }
        return format!("{ANONYMOUS_LAYER_PREFIX}{normalized_tag}");
    }
    let normalized = ParsedPosixPath::parse(identifier).to_posix_string();
    if normalized.is_empty() {
        "anon:root".to_owned()
    } else {
        normalized
    }
}

fn disambiguate_layer_id(base: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut suffix: u32 = 2;
    loop {
        let candidate = format!("{base}#{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn extract_stage_unit_context(stage: &Stage) -> Result<StageUnitContext> {
    let root = stage.root_layer();
    let meters_per_unit = read_stage_f64(stage, &root, "metersPerUnit")?
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_METERS_PER_UNIT);

    let up_axis = read_stage_text(stage, &root, "upAxis")?
        .filter(|axis| !axis.is_empty())
        .unwrap_or_else(|| DEFAULT_UP_AXIS.to_owned());

    let time_codes_per_second =
        read_authored_stage_f64(stage, &root, FieldKey::TimeCodesPerSecond.as_str())?;
    let frames_per_second =
        read_authored_stage_f64(stage, &root, FieldKey::FramesPerSecond.as_str())?;
    let start_time_code = read_authored_stage_f64(stage, &root, FieldKey::StartTimeCode.as_str())?;
    let end_time_code = read_authored_stage_f64(stage, &root, FieldKey::EndTimeCode.as_str())?;

    Ok(StageUnitContext {
        meters_per_unit,
        up_axis,
        time_codes_per_second,
        frames_per_second,
        start_time_code,
        end_time_code,
    })
}

fn read_stage_f64(stage: &Stage, root: &LayerHandle, field: &str) -> Result<Option<f64>> {
    if let Some(value) = stage
        .stage_metadata(field)
        .with_context(|| format!("reading stage metadata '{field}'"))?
        && let Some(number) = decode_f64_value(&value)
    {
        return Ok(Some(number));
    }
    let guard = root.try_borrow().context("borrowing root layer")?;
    Ok(guard
        .data()
        .try_field(&SdfPath::abs_root(), field)
        .with_context(|| format!("reading root layer field '{field}'"))?
        .and_then(|value| decode_f64_value(&value)))
}

fn read_authored_stage_f64(stage: &Stage, root: &LayerHandle, field: &str) -> Result<Option<f64>> {
    if !stage
        .has_authored_stage_metadata(field)
        .with_context(|| format!("checking authored stage metadata '{field}'"))?
    {
        let guard = root.try_borrow().context("borrowing root layer")?;
        if !guard.data().has_field(&SdfPath::abs_root(), field) {
            return Ok(None);
        }
    }
    read_stage_f64(stage, root, field)
}

fn read_stage_text(stage: &Stage, root: &LayerHandle, field: &str) -> Result<Option<String>> {
    if let Some(value) = stage
        .stage_metadata(field)
        .with_context(|| format!("reading stage metadata '{field}'"))?
        && let Some(text) = decode_text_value(&value)
    {
        return Ok(Some(text));
    }
    let guard = root.try_borrow().context("borrowing root layer")?;
    Ok(guard
        .data()
        .try_field(&SdfPath::abs_root(), field)
        .with_context(|| format!("reading root layer field '{field}'"))?
        .and_then(|value| decode_text_value(&value)))
}
