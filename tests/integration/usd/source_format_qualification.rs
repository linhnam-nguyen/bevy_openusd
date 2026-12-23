//! Shared deterministic fixtures, explicit layer mapping, format export, and
//! typed semantic equivalence checks for layered `.usda` and `.usdc` sources.
//!
//! Included by both the semantic equivalence integration test and the source
//! format baseline harness so both targets qualify the exact same layered
//! scenes and validate authored and composed data identically.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::mem;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use openusd::sdf::{self, AbstractData, AssetPath, LayerHandle};
use openusd::usd::{InitialLoadSet, PrimPredicate, Stage, TimeCode};
use openusd::usda::{self, TextWriter};
use openusd::usdc::{self, CrateWriter};
use openusd::vt::{Dictionary, Value};
use tempfile::TempDir;
use usd_semantic::SemanticConfig;

/// Mesh count in the reference layer of [`FixtureKind::GeometryHeavy`].
pub const GEOMETRY_BASE_MESH_COUNT: usize = 16;
/// Grid side length of each base mesh in [`FixtureKind::GeometryHeavy`].
pub const GEOMETRY_BASE_GRID_SIDE: usize = 25;
/// Mesh count in the payload layer of [`FixtureKind::GeometryHeavy`].
pub const GEOMETRY_PAYLOAD_MESH_COUNT: usize = 4;
/// Grid side length of each payload mesh in [`FixtureKind::GeometryHeavy`].
pub const GEOMETRY_PAYLOAD_GRID_SIDE: usize = 16;

const LAYER_REFERENCE_EXTENSIONS: [&str; 4] = [".usda", ".usdc", ".usd", ".usdz"];

/// Supported USD source layer encodings for fixture generation and export.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LayerFormat {
    Usda,
    Usdc,
}

impl LayerFormat {
    /// Returns the file extension including the leading dot.
    #[allow(dead_code)]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Usda => ".usda",
            Self::Usdc => ".usdc",
        }
    }

    /// Returns a lowercase label identifying the format.
    #[allow(dead_code)]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usda => "usda",
            Self::Usdc => "usdc",
        }
    }
}

/// Deterministic multi-layer scene recipes shared across test targets.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum FixtureKind {
    SmallComposed,
    GeometryHeavy,
}

/// Relative paths for one layer pair in a fixture mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixtureLayerSpec {
    pub stem: &'static str,
    pub usda_rel: &'static str,
    pub usdc_rel: &'static str,
}

const SMALL_COMPOSED_LAYERS: [FixtureLayerSpec; 3] = [
    FixtureLayerSpec {
        stem: "root",
        usda_rel: "root.usda",
        usdc_rel: "root.usdc",
    },
    FixtureLayerSpec {
        stem: "assembly",
        usda_rel: "assembly.usda",
        usdc_rel: "assembly.usdc",
    },
    FixtureLayerSpec {
        stem: "detail_payload",
        usda_rel: "detail_payload.usda",
        usdc_rel: "detail_payload.usdc",
    },
];

const GEOMETRY_HEAVY_LAYERS: [FixtureLayerSpec; 3] = [
    FixtureLayerSpec {
        stem: "root",
        usda_rel: "root.usda",
        usdc_rel: "root.usdc",
    },
    FixtureLayerSpec {
        stem: "geometry",
        usda_rel: "geometry.usda",
        usdc_rel: "geometry.usdc",
    },
    FixtureLayerSpec {
        stem: "detail_geometry",
        usda_rel: "detail_geometry.usda",
        usdc_rel: "detail_geometry.usdc",
    },
];

impl FixtureKind {
    /// Returns the canonical snake-case name of this fixture.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SmallComposed => "small_composed",
            Self::GeometryHeavy => "geometry_heavy",
        }
    }

    /// Returns the ordered layer specifications belonging to this fixture.
    pub const fn layer_specs(self) -> &'static [FixtureLayerSpec] {
        match self {
            Self::SmallComposed => &SMALL_COMPOSED_LAYERS,
            Self::GeometryHeavy => &GEOMETRY_HEAVY_LAYERS,
        }
    }

    /// Returns the relative root layer filename for `format`.
    #[allow(dead_code)]
    pub const fn root_layer_rel(self, format: LayerFormat) -> &'static str {
        let spec = &self.layer_specs()[0];
        match format {
            LayerFormat::Usda => spec.usda_rel,
            LayerFormat::Usdc => spec.usdc_rel,
        }
    }
}

/// Byte size and BLAKE3 digest for one file inside a fixture directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileDigest {
    pub byte_len: u64,
    pub blake3_hex: String,
}

/// Explicit bidirectional mapping between exact relative `.usda` and `.usdc`
/// layer paths belonging to a multi-layer fixture graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FixtureLayerMapping {
    root_stem: String,
    specs: Vec<OwnedLayerSpec>,
    usda_to_usdc: BTreeMap<String, String>,
    usdc_to_usda: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct OwnedLayerSpec {
    stem: String,
    usda_rel: String,
    usdc_rel: String,
}

impl FixtureLayerMapping {
    /// Builds the explicit relative layer mapping for `kind`.
    pub fn from_kind(kind: FixtureKind) -> Result<Self> {
        let specs = kind.layer_specs();
        ensure!(!specs.is_empty(), "fixture {} has no layers", kind.as_str());
        let mut owned = Vec::with_capacity(specs.len());
        let mut usda_to_usdc = BTreeMap::new();
        let mut usdc_to_usda = BTreeMap::new();
        for spec in specs {
            validate_relative_key(spec.usda_rel)?;
            validate_relative_key(spec.usdc_rel)?;
            ensure!(
                usda_to_usdc
                    .insert(spec.usda_rel.to_owned(), spec.usdc_rel.to_owned())
                    .is_none(),
                "duplicate usda relative layer path: {}",
                spec.usda_rel
            );
            ensure!(
                usdc_to_usda
                    .insert(spec.usdc_rel.to_owned(), spec.usda_rel.to_owned())
                    .is_none(),
                "duplicate usdc relative layer path: {}",
                spec.usdc_rel
            );
            owned.push(OwnedLayerSpec {
                stem: spec.stem.to_owned(),
                usda_rel: spec.usda_rel.to_owned(),
                usdc_rel: spec.usdc_rel.to_owned(),
            });
        }
        Ok(Self {
            root_stem: specs[0].stem.to_owned(),
            specs: owned,
            usda_to_usdc,
            usdc_to_usda,
        })
    }

    /// Returns the stem of the root layer.
    #[allow(dead_code)]
    pub fn root_stem(&self) -> &str {
        &self.root_stem
    }

    /// Returns the relative root layer filename for `format`.
    pub fn root_rel(&self, format: LayerFormat) -> Result<&str> {
        let spec = self
            .specs
            .iter()
            .find(|entry| entry.stem == self.root_stem)
            .with_context(|| {
                format!("root stem '{}' missing from layer mapping", self.root_stem)
            })?;
        Ok(match format {
            LayerFormat::Usda => &spec.usda_rel,
            LayerFormat::Usdc => &spec.usdc_rel,
        })
    }

    /// Returns the `(usda_rel, usdc_rel)` paths for every mapped layer.
    pub fn layer_pairs(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.specs.iter().map(|entry| {
            (
                entry.stem.as_str(),
                entry.usda_rel.as_str(),
                entry.usdc_rel.as_str(),
            )
        })
    }

    /// Returns the explicit relative-path map from `.usda` layers to `.usdc`.
    pub fn usda_to_usdc(&self) -> &BTreeMap<String, String> {
        &self.usda_to_usdc
    }

    /// Returns the explicit relative-path map from `.usdc` layers to `.usda`.
    #[allow(dead_code)]
    pub fn usdc_to_usda(&self) -> &BTreeMap<String, String> {
        &self.usdc_to_usda
    }

    /// Returns a map from `source_format` relative layer paths to
    /// `target_format` relative layer paths.
    pub fn export_map(
        &self,
        source_format: LayerFormat,
        target_format: LayerFormat,
    ) -> BTreeMap<String, String> {
        match (source_format, target_format) {
            (LayerFormat::Usda, LayerFormat::Usdc) => self.usda_to_usdc.clone(),
            (LayerFormat::Usdc, LayerFormat::Usda) => self.usdc_to_usda.clone(),
            (LayerFormat::Usda, LayerFormat::Usda) => self
                .usda_to_usdc
                .keys()
                .map(|path| (path.clone(), path.clone()))
                .collect(),
            (LayerFormat::Usdc, LayerFormat::Usdc) => self
                .usdc_to_usda
                .keys()
                .map(|path| (path.clone(), path.clone()))
                .collect(),
        }
    }

    /// Returns the canonicalization map translating `format` layer paths into
    /// their canonical `.usda` relative path spellings.
    fn canonical_map_for(&self, format: LayerFormat) -> BTreeMap<String, String> {
        match format {
            LayerFormat::Usda => self
                .usda_to_usdc
                .keys()
                .map(|path| (path.clone(), path.clone()))
                .collect(),
            LayerFormat::Usdc => self.usdc_to_usda.clone(),
        }
    }
}

/// Deterministic composed-stage counts produced by typed qualification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QualifiedSemanticSummary {
    pub prim_count: usize,
    pub mesh_count: usize,
    pub total_vertex_count: usize,
    pub total_face_count: usize,
    /// Total number of property descriptors emitted by
    /// `usd_semantic::extract_metadata` across all composed prims.
    pub semantic_metadata_count: usize,
    pub relationship_count: usize,
}

/// Typed equivalence summaries for both payload load policies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QualifiedPairReport {
    pub load_all: QualifiedSemanticSummary,
    pub load_none: QualifiedSemanticSummary,
}

/// Self-contained pair of qualified `.usda` and `.usdc` layered fixtures.
pub struct QualifiedFixturePair {
    _temp_dir: TempDir,
    pub kind: FixtureKind,
    pub mapping: FixtureLayerMapping,
    pub usda_dir: PathBuf,
    pub usdc_dir: PathBuf,
    pub usda_digests: BTreeMap<String, FileDigest>,
    pub usdc_digests: BTreeMap<String, FileDigest>,
    pub report: QualifiedPairReport,
}

impl QualifiedFixturePair {
    /// Returns the root `.usda` layer path.
    pub fn usda_root(&self) -> PathBuf {
        self.root_for(LayerFormat::Usda)
    }

    /// Returns the root `.usdc` layer path.
    #[allow(dead_code)]
    pub fn usdc_root(&self) -> PathBuf {
        self.root_for(LayerFormat::Usdc)
    }

    /// Returns the root layer path for `format`.
    pub fn root_for(&self, format: LayerFormat) -> PathBuf {
        let rel = self
            .mapping
            .root_rel(format)
            .expect("validated fixture mapping always contains its root layer");
        self.dir_for(format).join(rel)
    }

    /// Returns the directory containing layers for `format`.
    pub fn dir_for(&self, format: LayerFormat) -> &Path {
        match format {
            LayerFormat::Usda => &self.usda_dir,
            LayerFormat::Usdc => &self.usdc_dir,
        }
    }

    /// Returns the recorded file digests for `format`.
    #[allow(dead_code)]
    pub fn digests_for(&self, format: LayerFormat) -> &BTreeMap<String, FileDigest> {
        match format {
            LayerFormat::Usda => &self.usda_digests,
            LayerFormat::Usdc => &self.usdc_digests,
        }
    }

    /// Returns the `(usda_path, usdc_path)` pair for a mapped layer `stem`.
    #[allow(dead_code)]
    pub fn layer_pair(&self, stem: &str) -> Result<(PathBuf, PathBuf)> {
        let (_, usda_rel, usdc_rel) = self
            .mapping
            .layer_pairs()
            .find(|(entry_stem, _, _)| *entry_stem == stem)
            .with_context(|| {
                format!(
                    "unknown layer stem '{stem}' in fixture {}",
                    self.kind.as_str()
                )
            })?;
        Ok((self.usda_dir.join(usda_rel), self.usdc_dir.join(usdc_rel)))
    }
}

/// Builds a fresh layered `.usda` fixture, converts each layer individually to
/// `.usdc` using the explicit relative layer map, records digests for both
/// directories, and runs full authored and composed typed qualification.
pub fn build_and_qualify_fixture(kind: FixtureKind) -> Result<QualifiedFixturePair> {
    let mapping = FixtureLayerMapping::from_kind(kind)?;
    let temp_dir = tempfile::tempdir().context("create temporary fixture directory")?;
    let usda_dir = temp_dir.path().join("usda");
    let usdc_dir = temp_dir.path().join("usdc");
    fs::create_dir_all(&usda_dir).context("create usda fixture directory")?;
    fs::create_dir_all(&usdc_dir).context("create usdc fixture directory")?;

    let sources = build_fixture_sources(kind);
    let to_usdc = mapping.usda_to_usdc();
    for (stem, usda_rel, usdc_rel) in mapping.layer_pairs() {
        let content = sources
            .get(stem)
            .with_context(|| format!("missing fixture source for layer '{stem}'"))?;
        let usda_path = usda_dir.join(usda_rel);
        let usdc_path = usdc_dir.join(usdc_rel);
        if let Some(parent) = usda_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create directory for {}", usda_path.display()))?;
        }
        if let Some(parent) = usdc_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create directory for {}", usdc_path.display()))?;
        }
        fs::write(&usda_path, content)
            .with_context(|| format!("write usda layer {}", usda_path.display()))?;
        convert_usda_layer_to_usdc(&usda_path, &usdc_path, to_usdc)?;
    }

    let usda_digests = collect_directory_digests(&usda_dir)?;
    let usdc_digests = collect_directory_digests(&usdc_dir)?;
    let report = qualify_layer_set_pair(kind.as_str(), &usda_dir, &usdc_dir, &mapping)?;

    Ok(QualifiedFixturePair {
        _temp_dir: temp_dir,
        kind,
        mapping,
        usda_dir,
        usdc_dir,
        usda_digests,
        usdc_digests,
        report,
    })
}

/// Computes exact `(byte_len, blake3_hex)` digests for every file under `dir`.
pub fn collect_directory_digests(dir: &Path) -> Result<BTreeMap<String, FileDigest>> {
    let mut digests = BTreeMap::new();
    collect_directory_digests_inner(dir, dir, &mut digests)?;
    Ok(digests)
}

fn collect_directory_digests_inner(
    root: &Path,
    current: &Path,
    out: &mut BTreeMap<String, FileDigest>,
) -> Result<()> {
    let mut entries = Vec::new();
    for entry in
        fs::read_dir(current).with_context(|| format!("read directory {}", current.display()))?
    {
        entries.push(entry.with_context(|| format!("read entry in {}", current.display()))?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect file type of {}", path.display()))?;
        if file_type.is_dir() {
            collect_directory_digests_inner(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path.strip_prefix(root).with_context(|| {
                format!("strip prefix {} from {}", root.display(), path.display())
            })?;
            let rel_key = path_to_slash_string(rel);
            let bytes = fs::read(&path).with_context(|| format!("read file {}", path.display()))?;
            let digest = FileDigest {
                byte_len: u64::try_from(bytes.len()).context("file size overflow")?,
                blake3_hex: blake3::hash(&bytes).to_hex().to_string(),
            };
            out.insert(rel_key, digest);
        }
    }
    Ok(())
}

/// Verifies that `dir` contains the exact file set, sizes, and BLAKE3 digests
/// recorded in `expected`.
pub fn verify_directory_digests(dir: &Path, expected: &BTreeMap<String, FileDigest>) -> Result<()> {
    let actual = collect_directory_digests(dir)?;
    ensure!(
        actual == *expected,
        "directory digests changed for {}:\nexpected={expected:?}\nactual={actual:?}",
        dir.display()
    );
    Ok(())
}

/// Opens a composed stage from `root_path` under `load_set`.
pub fn open_stage(root_path: &Path, load_set: InitialLoadSet) -> Result<Stage> {
    let path_str = root_path
        .to_str()
        .with_context(|| format!("stage path is not valid UTF-8: {}", root_path.display()))?;
    Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .load(load_set)
        .open(path_str)
        .with_context(|| format!("open stage {path_str} ({load_set:?})"))
}

/// Returns every non-root composed prim path on `stage` in lexicographic order.
pub fn collect_prim_paths(stage: &Stage) -> Result<Vec<sdf::Path>> {
    let abs_root = sdf::Path::abs_root();
    let mut paths = Vec::new();
    stage
        .traverse(PrimPredicate::ALL, |path| {
            if *path != abs_root {
                paths.push(path.clone());
            }
        })
        .context("traverse composed stage")?;
    paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(paths)
}

/// Qualifies every mapped layer pair and both composed load policies
/// (`LoadAll` and `LoadNone`) between `usda_dir` and `usdc_dir`.
pub fn qualify_layer_set_pair(
    label: &str,
    usda_dir: &Path,
    usdc_dir: &Path,
    mapping: &FixtureLayerMapping,
) -> Result<QualifiedPairReport> {
    let usda_canonical = mapping.canonical_map_for(LayerFormat::Usda);
    let usdc_canonical = mapping.canonical_map_for(LayerFormat::Usdc);

    for (stem, usda_rel, usdc_rel) in mapping.layer_pairs() {
        let usda_path = usda_dir.join(usda_rel);
        let usdc_path = usdc_dir.join(usdc_rel);
        let usda_data = usda::read_file(&usda_path)
            .with_context(|| format!("open usda layer {}", usda_path.display()))?;
        let usdc_data = usdc::read_file(&usdc_path)
            .with_context(|| format!("open usdc layer {}", usdc_path.display()))?;
        assert_layer_data_equivalence(
            &format!("{label}/{stem}"),
            &usda_data,
            usdc_data.as_ref(),
            &usda_canonical,
            &usdc_canonical,
        )?;
    }

    let usda_root = usda_dir.join(mapping.root_rel(LayerFormat::Usda)?);
    let usdc_root = usdc_dir.join(mapping.root_rel(LayerFormat::Usdc)?);
    let load_all = assert_stage_equivalence(
        &usda_root,
        &usdc_root,
        InitialLoadSet::LoadAll,
        label,
        &usda_canonical,
        &usdc_canonical,
    )?;
    let load_none = assert_stage_equivalence(
        &usda_root,
        &usdc_root,
        InitialLoadSet::LoadNone,
        label,
        &usda_canonical,
        &usdc_canonical,
    )?;

    Ok(QualifiedPairReport {
        load_all,
        load_none,
    })
}

/// Qualifies an exported directory against the canonical `.usda` fixture
/// directory. Verifies the exact relative file set (no missing or stray files),
/// compares every layer's authored specs and fields (including unselected
/// variants), and independently reopens both root layers to assert composed
/// equivalence under `LoadAll` and `LoadNone`.
#[allow(dead_code)]
pub fn qualify_exported_directory(
    label: &str,
    canonical_usda_dir: &Path,
    exported_dir: &Path,
    exported_format: LayerFormat,
    mapping: &FixtureLayerMapping,
) -> Result<QualifiedPairReport> {
    let actual_files: Vec<String> = collect_directory_digests(exported_dir)?
        .into_keys()
        .collect();
    let mut expected_files: Vec<String> = mapping
        .layer_pairs()
        .map(|(_, usda_rel, usdc_rel)| match exported_format {
            LayerFormat::Usda => usda_rel.to_owned(),
            LayerFormat::Usdc => usdc_rel.to_owned(),
        })
        .collect();
    expected_files.sort();
    ensure!(
        actual_files == expected_files,
        "{label}: exported directory file set mismatch for {}\nexpected={expected_files:?}\nactual={actual_files:?}",
        exported_dir.display()
    );

    let left_map = mapping.canonical_map_for(LayerFormat::Usda);
    // Normalize exported layer references into canonical `.usda` spellings so
    // both sides compare in the same reference namespace.
    let right_map = mapping.canonical_map_for(exported_format);

    for (stem, usda_rel, usdc_rel) in mapping.layer_pairs() {
        let canonical_path = canonical_usda_dir.join(usda_rel);
        let canonical_data = usda::read_file(&canonical_path)
            .with_context(|| format!("open canonical usda layer {}", canonical_path.display()))?;
        let target_rel = match exported_format {
            LayerFormat::Usda => usda_rel,
            LayerFormat::Usdc => usdc_rel,
        };
        let exported_path = exported_dir.join(target_rel);
        let layer_label = format!("{label}:{stem}");
        match exported_format {
            LayerFormat::Usda => {
                let exported_data = usda::read_file(&exported_path).with_context(|| {
                    format!("open exported usda layer {}", exported_path.display())
                })?;
                assert_layer_data_equivalence(
                    &layer_label,
                    &canonical_data,
                    &exported_data,
                    &left_map,
                    &right_map,
                )?;
            }
            LayerFormat::Usdc => {
                let exported_data = usdc::read_file(&exported_path).with_context(|| {
                    format!("open exported usdc layer {}", exported_path.display())
                })?;
                assert_layer_data_equivalence(
                    &layer_label,
                    &canonical_data,
                    exported_data.as_ref(),
                    &left_map,
                    &right_map,
                )?;
            }
        }
    }

    let root_usda = canonical_usda_dir.join(mapping.root_rel(LayerFormat::Usda)?);
    let root_target = exported_dir.join(mapping.root_rel(exported_format)?);
    let load_all = assert_stage_equivalence(
        &root_usda,
        &root_target,
        InitialLoadSet::LoadAll,
        label,
        &left_map,
        &right_map,
    )?;
    let load_none = assert_stage_equivalence(
        &root_usda,
        &root_target,
        InitialLoadSet::LoadNone,
        label,
        &left_map,
        &right_map,
    )?;

    Ok(QualifiedPairReport {
        load_all,
        load_none,
    })
}

/// Returns every composed `Mesh` prim path on `stage` in lexicographic order,
/// using the same traversal predicate as stage qualification.
#[allow(dead_code)]
pub fn expected_mesh_paths(stage: &Stage) -> Result<Vec<sdf::Path>> {
    let mut mesh_paths = Vec::new();
    for path in collect_prim_paths(stage)? {
        let prim = stage
            .prim(path.clone())
            .with_context(|| format!("lookup composed prim {path}"))?;
        let prim_type = prim
            .type_name()
            .with_context(|| format!("read type_name for prim {path}"))?;
        if prim_type
            .as_ref()
            .is_some_and(|token| token.as_str() == "Mesh")
        {
            mesh_paths.push(path);
        }
    }
    Ok(mesh_paths)
}

/// Strictly compares authored specs, spec types, field lists, and normalized
/// typed field values across two layers. Any read or decode error fails closed.
pub fn assert_layer_data_equivalence(
    label: &str,
    left_data: &dyn AbstractData,
    right_data: &dyn AbstractData,
    left_map: &BTreeMap<String, String>,
    right_map: &BTreeMap<String, String>,
) -> Result<()> {
    let left_paths = left_data.spec_paths();
    let right_paths = right_data.spec_paths();
    ensure!(
        left_paths == right_paths,
        "layer {label}: authored spec paths differ\nleft={left_paths:?}\nright={right_paths:?}"
    );
    ensure!(
        !left_paths.is_empty(),
        "layer {label}: expected at least one authored spec"
    );

    for path in &left_paths {
        let left_type = left_data.spec_type(path);
        let right_type = right_data.spec_type(path);
        ensure!(
            left_type.is_some() && left_type == right_type,
            "layer {label} spec {path}: spec type differs (left={left_type:?}, right={right_type:?})"
        );

        let mut left_fields = left_data.list_fields(path).with_context(|| {
            format!("layer {label} spec {path}: left list_fields returned None")
        })?;
        let mut right_fields = right_data.list_fields(path).with_context(|| {
            format!("layer {label} spec {path}: right list_fields returned None")
        })?;
        left_fields.sort();
        right_fields.sort();
        ensure!(
            left_fields == right_fields,
            "layer {label} spec {path}: authored field lists differ\nleft={left_fields:?}\nright={right_fields:?}"
        );

        for field in &left_fields {
            let left_raw = left_data
                .try_field(path, field)
                .with_context(|| format!("read left {label} {path}.{field}"))?
                .ok_or_else(|| {
                    anyhow!(
                        "{label}: listed authored field '{field}' on '{path}' decoded to None on left layer"
                    )
                })?;
            let right_raw = right_data
                .try_field(path, field)
                .with_context(|| format!("read right {label} {path}.{field}"))?
                .ok_or_else(|| {
                    anyhow!(
                        "{label}: listed authored field '{field}' on '{path}' decoded to None on right layer"
                    )
                })?;
            let left_value =
                normalize_layer_field_for_comparison(field, path, left_raw.into_owned(), left_map)
                    .with_context(|| format!("normalize left {label} {path}.{field}"))?;
            let right_value = normalize_layer_field_for_comparison(
                field,
                path,
                right_raw.into_owned(),
                right_map,
            )
            .with_context(|| format!("normalize right {label} {path}.{field}"))?;
            ensure!(
                left_value == right_value,
                "layer {label} spec {path} field {field}: normalized values differ\nleft={left_value:?}\nright={right_value:?}"
            );
        }
    }
    Ok(())
}

/// Opens two composed stages from disk and compares them via
/// [`compare_stage_values`].
pub fn assert_stage_equivalence(
    left_root: &Path,
    right_root: &Path,
    load_set: InitialLoadSet,
    context: &str,
    left_map: &BTreeMap<String, String>,
    right_map: &BTreeMap<String, String>,
) -> Result<QualifiedSemanticSummary> {
    let left_stage = open_stage(left_root, load_set)?;
    let right_stage = open_stage(right_root, load_set)?;
    compare_stage_values(
        &left_stage,
        &right_stage,
        load_set,
        context,
        left_map,
        right_map,
    )
}

/// Strictly compares two borrowed composed stages across hierarchy, flags,
/// variants, metadata, semantic extraction, every attribute (type, default
/// value, and time samples), and every relationship target list.
pub fn compare_stage_values(
    left: &Stage,
    right: &Stage,
    load_set: InitialLoadSet,
    context: &str,
    left_map: &BTreeMap<String, String>,
    right_map: &BTreeMap<String, String>,
) -> Result<QualifiedSemanticSummary> {
    let semantic_config = SemanticConfig::default();

    let left_paths = collect_prim_paths(left)?;
    let right_paths = collect_prim_paths(right)?;
    ensure!(
        left_paths == right_paths,
        "{context} ({load_set:?}): composed prim paths differ\nleft={left_paths:?}\nright={right_paths:?}"
    );
    ensure!(
        !left_paths.is_empty(),
        "{context} ({load_set:?}): composed stage must not be empty"
    );

    let mut mesh_count = 0usize;
    let mut total_vertex_count = 0usize;
    let mut total_face_count = 0usize;
    let mut semantic_metadata_count = 0usize;
    let mut relationship_count = 0usize;

    for path in &left_paths {
        let left_prim = left
            .prim(path.clone())
            .with_context(|| format!("{context} ({load_set:?}): left prim {path} missing"))?;
        let right_prim = right
            .prim(path.clone())
            .with_context(|| format!("{context} ({load_set:?}): right prim {path} missing"))?;

        let left_type = left_prim.type_name().context("read left type_name")?;
        let right_type = right_prim.type_name().context("read right type_name")?;
        ensure!(
            left_type == right_type,
            "{context} ({load_set:?}) {path}: type_name differs ({left_type:?} vs {right_type:?})"
        );

        let left_loaded = left_prim.is_loaded().context("read left is_loaded")?;
        let right_loaded = right_prim.is_loaded().context("read right is_loaded")?;
        ensure!(
            left_loaded == right_loaded,
            "{context} ({load_set:?}) {path}: is_loaded differs ({left_loaded} vs {right_loaded})"
        );

        let left_active = left_prim.is_active().context("read left is_active")?;
        let right_active = right_prim.is_active().context("read right is_active")?;
        ensure!(
            left_active == right_active,
            "{context} ({load_set:?}) {path}: is_active differs ({left_active} vs {right_active})"
        );

        let left_defined = left_prim.is_defined().context("read left is_defined")?;
        let right_defined = right_prim.is_defined().context("read right is_defined")?;
        ensure!(
            left_defined == right_defined,
            "{context} ({load_set:?}) {path}: is_defined differs ({left_defined} vs {right_defined})"
        );

        compare_variant_sets(context, load_set, path, &left_prim, &right_prim)?;

        let left_custom_data = left_prim
            .metadata::<Value>("customData")
            .with_context(|| format!("{context} ({load_set:?}) {path}: read left customData"))?
            .map(|value| rewrite_value_with_map("customData", path, value, left_map))
            .transpose()?;
        let right_custom_data = right_prim
            .metadata::<Value>("customData")
            .with_context(|| format!("{context} ({load_set:?}) {path}: read right customData"))?
            .map(|value| rewrite_value_with_map("customData", path, value, right_map))
            .transpose()?;
        ensure!(
            left_custom_data == right_custom_data,
            "{context} ({load_set:?}) {path}: customData differs"
        );

        let left_semantic = usd_semantic::extract_metadata(left, path, &semantic_config)
            .with_context(|| {
                format!("{context} ({load_set:?}) {path}: extract left semantic metadata")
            })?;
        let right_semantic = usd_semantic::extract_metadata(right, path, &semantic_config)
            .with_context(|| {
                format!("{context} ({load_set:?}) {path}: extract right semantic metadata")
            })?;
        ensure!(
            left_semantic == right_semantic,
            "{context} ({load_set:?}) {path}: semantic metadata differs"
        );
        semantic_metadata_count += left_semantic.1.len();

        compare_attributes(
            context,
            load_set,
            path,
            &left_prim,
            &right_prim,
            left_map,
            right_map,
        )?;
        relationship_count +=
            compare_relationships(context, load_set, path, &left_prim, &right_prim)?;

        if left_type
            .as_ref()
            .is_some_and(|token| token.as_str() == "Mesh")
        {
            mesh_count += 1;
            let Some(Value::Vec3fVec(points)) = left_prim
                .attribute("points")
                .get::<Value>()
                .with_context(|| format!("{context} ({load_set:?}) {path}.points"))?
            else {
                bail!("{context} ({load_set:?}) {path}: expected Vec3fVec points attribute");
            };
            let Some(Value::IntVec(face_counts)) = left_prim
                .attribute("faceVertexCounts")
                .get::<Value>()
                .with_context(|| format!("{context} ({load_set:?}) {path}.faceVertexCounts"))?
            else {
                bail!(
                    "{context} ({load_set:?}) {path}: expected IntVec faceVertexCounts attribute"
                );
            };
            total_vertex_count += points.len();
            total_face_count += face_counts.len();
        }
    }

    Ok(QualifiedSemanticSummary {
        prim_count: left_paths.len(),
        mesh_count,
        total_vertex_count,
        total_face_count,
        semantic_metadata_count,
        relationship_count,
    })
}

/// Exports every layer listed in `mapping` from `stage` into `target_dir` as
/// `target_format`, cloning layer data in memory so the caller's live stage is
/// never mutated. Fails closed if any expected layer handle is missing or if an
/// unmapped layer reference is encountered.
#[allow(dead_code)]
pub fn export_stage_to_format(
    stage: &Stage,
    mapping: &BTreeMap<String, String>,
    target_dir: &Path,
    target_format: LayerFormat,
) -> Result<PathBuf> {
    ensure!(
        !mapping.is_empty(),
        "export layer mapping must not be empty"
    );
    let expected_ext = target_format.extension();
    for (src_rel, dst_rel) in mapping {
        validate_relative_key(src_rel)?;
        validate_relative_key(dst_rel)?;
        ensure!(
            dst_rel.ends_with(expected_ext),
            "export destination '{dst_rel}' (from '{src_rel}') does not match target format {expected_ext}"
        );
    }

    let root_handle = stage.root_layer();
    let root_dir = layer_parent_dir(&root_handle)?;
    let root_rel = relative_layer_key(&root_dir, &root_handle)?;
    let root_dst_rel = mapping
        .get(&root_rel)
        .with_context(|| format!("stage root layer '{root_rel}' is missing from export mapping"))?;

    // Reference and payload layers load on demand during traversal; under LoadNone,
    // unloaded payload layers remain absent so missing-layer checks still fail closed.
    let _ = collect_prim_paths(stage)?;

    let mut available_layers: BTreeMap<String, LayerHandle> = BTreeMap::new();
    let root_key = root_rel.clone();
    available_layers.insert(root_key, root_handle);
    for identifier in stage.layer_identifiers() {
        let Some(handle) = stage
            .layer(&identifier)
            .with_context(|| format!("lookup stage layer '{identifier}'"))?
        else {
            bail!("stage listed layer identifier '{identifier}' without returning a handle");
        };
        let rel_key = relative_layer_key(&root_dir, &handle)?;
        available_layers.insert(rel_key, handle);
    }

    fs::create_dir_all(target_dir)
        .with_context(|| format!("create export directory {}", target_dir.display()))?;

    for (src_rel, dst_rel) in mapping {
        let handle = available_layers.get(src_rel).with_context(|| {
            format!(
                "expected layer '{src_rel}' is not loaded on stage (available: {:?})",
                available_layers.keys().collect::<Vec<_>>()
            )
        })?;
        let mut cloned_data = {
            let guard = handle
                .try_borrow()
                .with_context(|| format!("borrow layer '{src_rel}' for export"))?;
            sdf::Data::from_abstract(guard.data())
                .with_context(|| format!("clone AbstractData for layer '{src_rel}'"))?
        };
        rewrite_layer_data_with_map(&mut cloned_data, mapping)
            .with_context(|| format!("rewrite layer arcs while exporting '{src_rel}'"))?;

        let dst_path = target_dir.join(dst_rel);
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create directory for {}", dst_path.display()))?;
        }
        match target_format {
            LayerFormat::Usda => TextWriter::write_to_file(&cloned_data, &dst_path)
                .with_context(|| format!("write exported usda layer {}", dst_path.display()))?,
            LayerFormat::Usdc => CrateWriter::write_to_file(&cloned_data, &dst_path)
                .with_context(|| format!("write exported usdc layer {}", dst_path.display()))?,
        }
    }

    Ok(target_dir.join(root_dst_rel))
}

fn compare_variant_sets(
    context: &str,
    load_set: InitialLoadSet,
    path: &sdf::Path,
    left_prim: &openusd::usd::Prim,
    right_prim: &openusd::usd::Prim,
) -> Result<()> {
    let mut left_sets = left_prim
        .variant_sets()
        .names()
        .context("read left variant set names")?;
    let mut right_sets = right_prim
        .variant_sets()
        .names()
        .context("read right variant set names")?;
    left_sets.sort();
    right_sets.sort();
    ensure!(
        left_sets == right_sets,
        "{context} ({load_set:?}) {path}: variant set names differ ({left_sets:?} vs {right_sets:?})"
    );
    for set_name in &left_sets {
        let left_set = left_prim.variant_sets().get(set_name);
        let right_set = right_prim.variant_sets().get(set_name);
        let left_names = left_set.names().context("read left variant names")?;
        let right_names = right_set.names().context("read right variant names")?;
        ensure!(
            left_names == right_names,
            "{context} ({load_set:?}) {path} variantSet {set_name}: names differ ({left_names:?} vs {right_names:?})"
        );
        let left_selection = left_set
            .selection()
            .context("read left variant selection")?;
        let right_selection = right_set
            .selection()
            .context("read right variant selection")?;
        ensure!(
            left_selection == right_selection,
            "{context} ({load_set:?}) {path} variantSet {set_name}: selection differs ({left_selection:?} vs {right_selection:?})"
        );
    }
    Ok(())
}

fn compare_attributes(
    context: &str,
    load_set: InitialLoadSet,
    path: &sdf::Path,
    left_prim: &openusd::usd::Prim,
    right_prim: &openusd::usd::Prim,
    left_map: &BTreeMap<String, String>,
    right_map: &BTreeMap<String, String>,
) -> Result<()> {
    let mut left_attrs = left_prim
        .attributes()
        .with_context(|| format!("{context} ({load_set:?}) {path}: list left attributes"))?;
    let mut right_attrs = right_prim
        .attributes()
        .with_context(|| format!("{context} ({load_set:?}) {path}: list right attributes"))?;
    left_attrs.sort_by(|left, right| left.name().cmp(right.name()));
    right_attrs.sort_by(|left, right| left.name().cmp(right.name()));

    let left_names: Vec<&str> = left_attrs
        .iter()
        .map(openusd::usd::Attribute::name)
        .collect();
    let right_names: Vec<&str> = right_attrs
        .iter()
        .map(openusd::usd::Attribute::name)
        .collect();
    ensure!(
        left_names == right_names,
        "{context} ({load_set:?}) {path}: attribute lists differ\nleft={left_names:?}\nright={right_names:?}"
    );

    for (left_attr, right_attr) in left_attrs.iter().zip(right_attrs.iter()) {
        let attr_name = left_attr.name();
        let left_type = left_attr.type_name().with_context(|| {
            format!("{context} ({load_set:?}) {path}.{attr_name}: left type_name")
        })?;
        let right_type = right_attr.type_name().with_context(|| {
            format!("{context} ({load_set:?}) {path}.{attr_name}: right type_name")
        })?;
        ensure!(
            left_type == right_type
                && left_type.as_ref().map(|t| t.as_str())
                    == right_type.as_ref().map(|t| t.as_str()),
            "{context} ({load_set:?}) {path}.{attr_name}: type_name differs ({left_type:?} vs {right_type:?})"
        );

        let left_default = left_attr
            .get::<Value>()
            .with_context(|| format!("{context} ({load_set:?}) {path}.{attr_name}: left default"))?
            .map(|value| rewrite_value_with_map(attr_name, path, value, left_map))
            .transpose()?;
        let right_default = right_attr
            .get::<Value>()
            .with_context(|| format!("{context} ({load_set:?}) {path}.{attr_name}: right default"))?
            .map(|value| rewrite_value_with_map(attr_name, path, value, right_map))
            .transpose()?;
        ensure!(
            left_default == right_default,
            "{context} ({load_set:?}) {path}.{attr_name}: default value differs\nleft={left_default:?}\nright={right_default:?}"
        );

        let left_samples = left_attr
            .time_samples()
            .with_context(|| {
                format!("{context} ({load_set:?}) {path}.{attr_name}: left time_samples")
            })?
            .map(|samples| normalize_time_samples(attr_name, path, samples, left_map))
            .transpose()?;
        let right_samples = right_attr
            .time_samples()
            .with_context(|| {
                format!("{context} ({load_set:?}) {path}.{attr_name}: right time_samples")
            })?
            .map(|samples| normalize_time_samples(attr_name, path, samples, right_map))
            .transpose()?;
        ensure!(
            left_samples == right_samples,
            "{context} ({load_set:?}) {path}.{attr_name}: timeSamples differ"
        );

        if let Some(samples) = &left_samples {
            for (time, _) in samples {
                let time_code = TimeCode::new(*time);
                let left_at = left_attr
                    .get_at::<Value>(time_code)
                    .with_context(|| {
                        format!("{context} ({load_set:?}) {path}.{attr_name}@{time}: left get_at")
                    })?
                    .map(|value| rewrite_value_with_map(attr_name, path, value, left_map))
                    .transpose()?;
                let right_at = right_attr
                    .get_at::<Value>(time_code)
                    .with_context(|| {
                        format!("{context} ({load_set:?}) {path}.{attr_name}@{time}: right get_at")
                    })?
                    .map(|value| rewrite_value_with_map(attr_name, path, value, right_map))
                    .transpose()?;
                ensure!(
                    left_at == right_at,
                    "{context} ({load_set:?}) {path}.{attr_name}@{time}: sampled value differs"
                );
            }
        }
    }
    Ok(())
}

fn compare_relationships(
    context: &str,
    load_set: InitialLoadSet,
    path: &sdf::Path,
    left_prim: &openusd::usd::Prim,
    right_prim: &openusd::usd::Prim,
) -> Result<usize> {
    let mut left_rels = left_prim
        .relationships()
        .with_context(|| format!("{context} ({load_set:?}) {path}: list left relationships"))?;
    let mut right_rels = right_prim
        .relationships()
        .with_context(|| format!("{context} ({load_set:?}) {path}: list right relationships"))?;
    left_rels.sort_by(|left, right| left.name().cmp(right.name()));
    right_rels.sort_by(|left, right| left.name().cmp(right.name()));

    let left_names: Vec<&str> = left_rels
        .iter()
        .map(openusd::usd::Relationship::name)
        .collect();
    let right_names: Vec<&str> = right_rels
        .iter()
        .map(openusd::usd::Relationship::name)
        .collect();
    ensure!(
        left_names == right_names,
        "{context} ({load_set:?}) {path}: relationship lists differ\nleft={left_names:?}\nright={right_names:?}"
    );

    for (left_rel, right_rel) in left_rels.iter().zip(right_rels.iter()) {
        let rel_name = left_rel.name();
        let left_targets = left_rel
            .targets()
            .with_context(|| format!("{context} ({load_set:?}) {path}.{rel_name}: left targets"))?;
        let right_targets = right_rel.targets().with_context(|| {
            format!("{context} ({load_set:?}) {path}.{rel_name}: right targets")
        })?;
        ensure!(
            left_targets == right_targets,
            "{context} ({load_set:?}) {path}.{rel_name}: targets differ\nleft={left_targets:?}\nright={right_targets:?}"
        );
    }
    Ok(left_rels.len())
}

fn convert_usda_layer_to_usdc(
    usda_path: &Path,
    usdc_path: &Path,
    mapping: &BTreeMap<String, String>,
) -> Result<()> {
    let mut data = usda::read_file(usda_path)
        .with_context(|| format!("read usda layer {}", usda_path.display()))?;
    rewrite_layer_data_with_map(&mut data, mapping)
        .with_context(|| format!("rewrite layer arcs in {}", usda_path.display()))?;
    CrateWriter::write_to_file(&data, usdc_path)
        .with_context(|| format!("write usdc layer {}", usdc_path.display()))?;
    Ok(())
}

fn normalize_layer_field_for_comparison(
    field: &str,
    spec_path: &sdf::Path,
    value: Value,
    mapping: &BTreeMap<String, String>,
) -> Result<Value> {
    let normalized = rewrite_value_with_map(field, spec_path, value, mapping)?;
    // `usda::TextWriter` sorts emitted prim properties (`propertyChildren`) and
    // variant names (`variantChildren`) by name when serializing text, whereas
    // `usdc::CrateWriter` retains insertion order. Explicit property ordering
    // lives in `propertyOrder`, and all other arrays and list ops keep strict
    // order comparison.
    if matches!(field, "propertyChildren" | "variantChildren")
        && let Value::TokenVec(mut tokens) = normalized
    {
        tokens.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        return Ok(Value::TokenVec(tokens));
    }
    Ok(normalized)
}

fn rewrite_layer_data_with_map(
    data: &mut sdf::Data,
    mapping: &BTreeMap<String, String>,
) -> Result<()> {
    let paths = data.spec_paths();
    for path in paths {
        let fields = data
            .list_fields(&path)
            .with_context(|| format!("spec {path}: list_fields returned None"))?;
        for field in fields {
            let value = data
                .try_field(&path, &field)
                .with_context(|| format!("read {path}.{field}"))?
                .with_context(|| format!("listed field {path}.{field} missing"))?
                .into_owned();
            let rewritten = rewrite_value_with_map(&field, &path, value, mapping)?;
            data.set_field(&path, &field, rewritten);
        }
    }
    Ok(())
}

fn normalize_time_samples(
    attr_name: &str,
    spec_path: &sdf::Path,
    samples: Vec<(f64, Value)>,
    mapping: &BTreeMap<String, String>,
) -> Result<Vec<(f64, Value)>> {
    let mut normalized = Vec::with_capacity(samples.len());
    for (time, sample) in samples {
        normalized.push((
            time,
            rewrite_value_with_map(attr_name, spec_path, sample, mapping)?,
        ));
    }
    normalized.sort_by(|left, right| left.0.total_cmp(&right.0));
    Ok(normalized)
}

fn rewrite_dictionary_with_map(
    field: &str,
    spec_path: &sdf::Path,
    dict: Dictionary,
    mapping: &BTreeMap<String, String>,
) -> Result<Dictionary> {
    let mut out = Dictionary::new();
    for (key, value) in dict {
        let rewritten = rewrite_value_with_map(field, spec_path, value, mapping)?;
        out.insert(key, rewritten);
    }
    Ok(out)
}

fn rewrite_value_with_map(
    field: &str,
    spec_path: &sdf::Path,
    value: Value,
    mapping: &BTreeMap<String, String>,
) -> Result<Value> {
    match value {
        Value::ReferenceListOp(mut op) => {
            let mut rewrite_err: Option<anyhow::Error> = None;
            op.update(|reference| {
                if rewrite_err.is_some() {
                    return;
                }
                if !reference.asset_path.is_empty() {
                    match map_required_layer_path(&reference.asset_path, mapping, field, spec_path)
                    {
                        Ok(mapped) => reference.asset_path = mapped,
                        Err(err) => {
                            rewrite_err = Some(err);
                            return;
                        }
                    }
                }
                let custom_data = mem::take(&mut reference.custom_data);
                match rewrite_dictionary_with_map(field, spec_path, custom_data, mapping) {
                    Ok(dict) => reference.custom_data = dict,
                    Err(err) => rewrite_err = Some(err),
                }
            });
            if let Some(err) = rewrite_err {
                return Err(err);
            }
            Ok(Value::ReferenceListOp(op))
        }
        Value::PayloadListOp(mut op) => {
            let mut rewrite_err: Option<anyhow::Error> = None;
            op.update(|payload| {
                if rewrite_err.is_some() || payload.asset_path.is_empty() {
                    return;
                }
                match map_required_layer_path(&payload.asset_path, mapping, field, spec_path) {
                    Ok(mapped) => payload.asset_path = mapped,
                    Err(err) => rewrite_err = Some(err),
                }
            });
            if let Some(err) = rewrite_err {
                return Err(err);
            }
            Ok(Value::PayloadListOp(op))
        }
        Value::Payload(mut payload) => {
            if !payload.asset_path.is_empty() {
                payload.asset_path =
                    map_required_layer_path(&payload.asset_path, mapping, field, spec_path)?;
            }
            Ok(Value::Payload(payload))
        }
        Value::StringListOp(mut op) if field == "subLayers" => {
            let mut rewrite_err: Option<anyhow::Error> = None;
            op.update(|layer_path| {
                if rewrite_err.is_some() || layer_path.is_empty() {
                    return;
                }
                match map_required_layer_path(layer_path, mapping, field, spec_path) {
                    Ok(mapped) => *layer_path = mapped,
                    Err(err) => rewrite_err = Some(err),
                }
            });
            if let Some(err) = rewrite_err {
                return Err(err);
            }
            Ok(Value::StringListOp(op))
        }
        Value::StringVec(values) if field == "subLayers" => {
            let mut mapped = Vec::with_capacity(values.len());
            for layer_path in values {
                if layer_path.is_empty() {
                    mapped.push(layer_path);
                } else {
                    mapped.push(map_required_layer_path(
                        &layer_path,
                        mapping,
                        field,
                        spec_path,
                    )?);
                }
            }
            Ok(Value::StringVec(mapped))
        }
        Value::AssetPath(asset_path) => Ok(Value::AssetPath(AssetPath::new(
            map_asset_path_if_layer(asset_path.as_str(), mapping, field, spec_path)?,
        ))),
        Value::AssetPathVec(asset_paths) => {
            let mut mapped = Vec::with_capacity(asset_paths.len());
            for asset_path in asset_paths {
                mapped.push(AssetPath::new(map_asset_path_if_layer(
                    asset_path.as_str(),
                    mapping,
                    field,
                    spec_path,
                )?));
            }
            Ok(Value::AssetPathVec(mapped))
        }
        Value::Dictionary(dict) => Ok(Value::Dictionary(rewrite_dictionary_with_map(
            field, spec_path, dict, mapping,
        )?)),
        Value::UnregisteredDictionary(dict) => Ok(Value::UnregisteredDictionary(
            rewrite_dictionary_with_map(field, spec_path, dict, mapping)?,
        )),
        Value::TimeSamples(samples) => Ok(Value::TimeSamples(normalize_time_samples(
            field, spec_path, samples, mapping,
        )?)),
        other => Ok(other),
    }
}

fn map_asset_path_if_layer(
    asset_path: &str,
    mapping: &BTreeMap<String, String>,
    field: &str,
    spec_path: &sdf::Path,
) -> Result<String> {
    if is_layer_path(asset_path) {
        map_required_layer_path(asset_path, mapping, field, spec_path)
    } else {
        Ok(asset_path.to_owned())
    }
}

fn map_required_layer_path(
    asset_path: &str,
    mapping: &BTreeMap<String, String>,
    field: &str,
    spec_path: &sdf::Path,
) -> Result<String> {
    let normalized = asset_path.replace('\\', "/");
    let (prefix, bare) = match normalized.strip_prefix("./") {
        Some(rest) => ("./", rest),
        None => ("", normalized.as_str()),
    };
    let Some(mapped) = mapping.get(bare) else {
        bail!("unmapped relative layer reference '{asset_path}' at {spec_path}.{field}");
    };
    Ok(format!("{prefix}{mapped}"))
}

fn is_layer_path(asset_path: &str) -> bool {
    let lower = asset_path.to_ascii_lowercase();
    LAYER_REFERENCE_EXTENSIONS
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn validate_relative_key(rel_path: &str) -> Result<()> {
    ensure!(
        !rel_path.is_empty(),
        "relative layer path must not be empty"
    );
    let path = Path::new(rel_path);
    ensure!(
        !path.is_absolute(),
        "layer mapping path must be relative, got '{rel_path}'"
    );
    for component in path.components() {
        ensure!(
            matches!(component, Component::Normal(_)),
            "layer mapping path must be normalized without '.' or '..': '{rel_path}'"
        );
    }
    ensure!(
        !rel_path.contains('\\'),
        "layer mapping path must use forward slashes: '{rel_path}'"
    );
    Ok(())
}

fn layer_parent_dir(layer: &LayerHandle) -> Result<PathBuf> {
    let guard = layer.try_borrow().context("borrow root layer handle")?;
    let raw = guard.resolved_path().unwrap_or_else(|| guard.identifier());
    let path = normalize_fs_path(Path::new(raw));
    let parent = path
        .parent()
        .with_context(|| format!("layer path '{}' has no parent directory", path.display()))?;
    Ok(parent.to_path_buf())
}

fn relative_layer_key(root_dir: &Path, layer: &LayerHandle) -> Result<String> {
    let guard = layer.try_borrow().context("borrow layer handle")?;
    let raw = guard.resolved_path().unwrap_or_else(|| guard.identifier());
    let path = normalize_fs_path(Path::new(raw));
    let rel = path.strip_prefix(root_dir).with_context(|| {
        format!(
            "layer '{}' lies outside root directory '{}'",
            path.display(),
            root_dir.display()
        )
    })?;
    Ok(path_to_slash_string(rel))
}

fn normalize_fs_path(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(&canonical)
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

fn path_to_slash_string(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        if let Component::Normal(segment) = component {
            parts.push(segment.to_string_lossy().into_owned());
        }
    }
    parts.join("/")
}

fn build_fixture_sources(kind: FixtureKind) -> BTreeMap<&'static str, String> {
    match kind {
        FixtureKind::SmallComposed => build_small_composed_sources(),
        FixtureKind::GeometryHeavy => build_geometry_heavy_sources(),
    }
}

fn build_small_composed_sources() -> BTreeMap<&'static str, String> {
    let assembly_usda = r#"#usda 1.0
(
    defaultPrim = "Assembly"
    upAxis = "Y"
    metersPerUnit = 1.0
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 24
)

def Xform "Assembly" (
    prepend apiSchemas = ["SceneGraphPrimAPI"]
    customData = {
        string author = "fixture"
        int level = 2
        bool structural = true
    }
)
{
    token ui:displayName = "Beam Assembly"
    custom string bim:category = "Structural Framing"
    custom int bim:elementId = 4012
    custom double bim:nominalLength = 4.5
    custom token[] bim:tags = ["steel", "primary", "fire-rated"]
    custom float[] bim:sectionFactors = [0.25, 0.5, 0.75, 1.0]
    custom float custom:loadFactor = 0.5
    custom float custom:loadFactor.timeSamples = {
        0: 0.5,
        12: 1.25,
        24: 0.75,
    }

    def Mesh "BeamMesh" (
        customData = {
            string elementType = "beam"
            int revision = 1
        }
    )
    {
        bool doubleSided = true
        custom string bim:material = "S355 Steel"
        custom int bim:partCount = 4
        custom double bim:massKg = 182.5
        point3f[] points = [(0, 0, 0), (4, 0, 0), (4, 0.5, 0), (0, 0.5, 0), (0, 0, 0.5), (4, 0, 0.5), (4, 0.5, 0.5), (0, 0.5, 0.5)]
        int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]
        int[] faceVertexIndices = [0, 1, 2, 3, 4, 7, 6, 5, 0, 4, 5, 1, 2, 6, 7, 3, 0, 3, 7, 4, 1, 5, 6, 2]
        normal3f[] normals = [(0, 0, -1), (0, 0, 1), (0, -1, 0), (0, 1, 0), (-1, 0, 0), (1, 0, 0)]
    }
}
"#;

    let payload_usda = r#"#usda 1.0
(
    defaultPrim = "Detail"
    upAxis = "Y"
    metersPerUnit = 1.0
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 24
)

def Xform "Detail" (
    prepend apiSchemas = ["SceneGraphPrimAPI"]
    customData = {
        string domain = "envelope"
        int version = 4
    }
)
{
    token ui:displayName = "Facade Detail"
    custom string bim:category = "Curtain Panel"
    custom int bim:elementId = 8084
    custom double bim:uValue = 1.25
    custom token[] bim:tags = ["aluminum", "glazed"]
    custom float[] bim:layerThicknessMm = [6.0, 12.0, 6.0]

    def Mesh "PanelMesh" (
        customData = {
            string elementType = "panel"
        }
    )
    {
        bool doubleSided = false
        custom string bim:glazing = "Triple Low-E"
        custom float custom:thermalIndex = 0.25
        custom float custom:thermalIndex.timeSamples = {
            0: 0.25,
            12: 0.5,
            24: 1.0,
        }
        point3f[] points = [(0, 0, 0), (2, 0, 0), (2, 3, 0), (0, 3, 0)]
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0, 1, 2, 3]
        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1), (0, 0, 1)]
    }
}
"#;

    let root_usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
    metersPerUnit = 1.0
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 24
)

def Xform "World" (
    prepend apiSchemas = ["SceneGraphPrimAPI"]
    customData = {
        string project = "equivalent_layers"
        int schemaVersion = 1
    }
)
{
    token ui:displayName = "Project World"
    custom string bim:site = "North Campus"
    custom int bim:floorCount = 5
    custom double bim:grossAreaM2 = 1250.5
    custom token[] bim:disciplines = ["structure", "architecture"]
    custom float[] bim:elevations = [0.0, 3.5, 7.0, 10.5]
    rel bim:linkedAssembly = </World/Assembly>

    def Xform "Assembly" (
        prepend apiSchemas = ["SceneGraphPrimAPI"]
        prepend references = @./assembly.usda@
        customData = {
            string arcKind = "reference"
        }
    )
    {
        token ui:displayName = "Main Frame"
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            12: (2.5, 1.25, 0),
            24: (5, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "DetailNode" (
        prepend apiSchemas = ["SceneGraphPrimAPI"]
        prepend payload = @./detail_payload.usda@
        prepend variantSets = ["lod"]
        variants = {
            string lod = "high"
        }
        customData = {
            string arcKind = "payload"
            int revision = 3
        }
    )
    {
        token ui:displayName = "Detail Assembly"
        custom string bim:discipline = "Architectural"

        variantSet "lod" = {
            "low" {
                custom string bim:detailTier = "low"
                custom double bim:toleranceMm = 10.0
            }
            "high" {
                custom string bim:detailTier = "high"
                custom double bim:toleranceMm = 1.5
            }
        }
    }
}
"#;

    BTreeMap::from([
        ("root", root_usda.to_owned()),
        ("assembly", assembly_usda.to_owned()),
        ("detail_payload", payload_usda.to_owned()),
    ])
}

fn build_geometry_heavy_sources() -> BTreeMap<&'static str, String> {
    let mut geometry_usda = String::from(
        "#usda 1.0\n\
         (\n\
             defaultPrim = \"GeometryRoot\"\n\
             upAxis = \"Y\"\n\
             metersPerUnit = 1.0\n\
         )\n\n\
         def Xform \"GeometryRoot\" (\n\
             prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n\
             customData = {\n\
                 string bundle = \"dense_panels\"\n\
                 int meshCount = 16\n\
             }\n\
         )\n\
         {\n\
             token ui:displayName = \"Dense Panel Array\"\n\
             custom string bim:category = \"Roof Cladding\"\n",
    );
    for mesh_index in 0..GEOMETRY_BASE_MESH_COUNT {
        geometry_usda.push_str(&build_grid_mesh_usda(
            "Mesh",
            mesh_index,
            GEOMETRY_BASE_GRID_SIDE,
            10_000,
            0.0,
        ));
    }
    geometry_usda.push_str("}\n");

    let mut detail_usda = String::from(
        "#usda 1.0\n\
         (\n\
             defaultPrim = \"DetailGeometryRoot\"\n\
             upAxis = \"Y\"\n\
             metersPerUnit = 1.0\n\
         )\n\n\
         def Xform \"DetailGeometryRoot\" (\n\
             prepend apiSchemas = [\"UsdUISceneGraphPrimAPI\"]\n\
             customData = {\n\
                 string bundle = \"detail_panels\"\n\
                 int meshCount = 4\n\
             }\n\
         )\n\
         {\n\
             token ui:displayName = \"Detail Panel Array\"\n\
             custom string bim:category = \"Fascia Trim\"\n",
    );
    for mesh_index in 0..GEOMETRY_PAYLOAD_MESH_COUNT {
        detail_usda.push_str(&build_grid_mesh_usda(
            "DetailMesh",
            mesh_index,
            GEOMETRY_PAYLOAD_GRID_SIDE,
            20_000,
            40.0,
        ));
    }
    detail_usda.push_str("}\n");

    let root_usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
    metersPerUnit = 1.0
)

def Xform "World" (
    prepend apiSchemas = ["SceneGraphPrimAPI"]
    customData = {
        string project = "geometry_heavy"
        int gridSide = 25
    }
)
{
    token ui:displayName = "Geometry World"
    custom string bim:site = "South Yard"
    custom int bim:zoneId = 7
    custom double bim:spanMeters = 32.0
    custom token[] bim:tags = ["cladding", "dense", "verified"]
    custom float[] bim:weights = [1.0, 2.5, 4.0]
    rel bim:primaryMesh = </World/Geometry/Mesh_00>

    def Xform "Geometry" (
        prepend references = @./geometry.usda@
        customData = {
            string arcKind = "reference"
        }
    )
    {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "DetailGeometry" (
        prepend apiSchemas = ["SceneGraphPrimAPI"]
        prepend payload = @./detail_geometry.usda@
        prepend variantSets = ["lod"]
        variants = {
            string lod = "high"
        }
        customData = {
            string arcKind = "payload"
            int revision = 2
        }
    )
    {
        token ui:displayName = "Detail Geometry"
        custom string bim:discipline = "Architectural"

        variantSet "lod" = {
            "low" {
                custom string bim:detailTier = "low"
                custom double bim:toleranceMm = 8.0
            }
            "high" {
                custom string bim:detailTier = "high"
                custom double bim:toleranceMm = 1.0
            }
        }
    }
}
"#;

    BTreeMap::from([
        ("root", root_usda.to_owned()),
        ("geometry", geometry_usda),
        ("detail_geometry", detail_usda),
    ])
}

fn build_grid_mesh_usda(
    name_prefix: &str,
    mesh_index: usize,
    grid_side: usize,
    element_id_base: usize,
    base_z_offset: f32,
) -> String {
    let double_sided = mesh_index % 2 == 0;
    let x_offset = ((mesh_index % 4) * 8) as f32;
    let z_offset = base_z_offset + ((mesh_index / 4) * 8) as f32;
    let quad_side = grid_side - 1;
    let quad_count = quad_side * quad_side;

    let mut out = String::new();
    writeln!(
        &mut out,
        "    def Mesh \"{name_prefix}_{mesh_index:02}\" (\n\
             customData = {{\n\
                 string panelId = \"{name_prefix}-{mesh_index:02}\"\n\
                 int meshIndex = {mesh_index}\n\
             }}\n\
         )\n\
         {{\n\
             bool doubleSided = {double_sided}\n\
             custom string bim:category = \"Panel\"\n\
             custom int bim:elementId = {}\n\
             custom double bim:areaM2 = {:.2}\n\
             custom token[] bim:tags = [\"grid\", \"quad\"]\n\
             custom float[] bim:coefficients = [0.5, 1.0, 1.5]",
        element_id_base + mesh_index,
        (quad_side as f64) * 0.25 * (quad_side as f64) * 0.25
    )
    .expect("format mesh header");

    out.push_str("        point3f[] points = [");
    let mut first = true;
    for row in 0..grid_side {
        for col in 0..grid_side {
            if !first {
                out.push_str(", ");
            }
            first = false;
            let x = x_offset + (col as f32) * 0.25;
            let y = ((row + col + mesh_index) % 4) as f32 * 0.125;
            let z = z_offset + (row as f32) * 0.25;
            write!(&mut out, "({x}, {y}, {z})").expect("format mesh point");
        }
    }
    out.push_str("]\n");

    out.push_str("        int[] faceVertexCounts = [");
    for quad in 0..quad_count {
        if quad > 0 {
            out.push_str(", ");
        }
        out.push('4');
    }
    out.push_str("]\n");

    out.push_str("        int[] faceVertexIndices = [");
    let mut first_index = true;
    for row in 0..quad_side {
        for col in 0..quad_side {
            if !first_index {
                out.push_str(", ");
            }
            first_index = false;
            let v0 = row * grid_side + col;
            let v1 = v0 + 1;
            let v2 = v0 + grid_side + 1;
            let v3 = v0 + grid_side;
            write!(&mut out, "{v0}, {v1}, {v2}, {v3}").expect("format quad indices");
        }
    }
    out.push_str("]\n");

    let normal_y: f32 = if double_sided { 1.0 } else { -1.0 };
    out.push_str("        normal3f[] normals = [");
    let vertex_count = grid_side * grid_side;
    for idx in 0..vertex_count {
        if idx > 0 {
            out.push_str(", ");
        }
        write!(&mut out, "(0, {normal_y}, 0)").expect("format mesh normal");
    }
    out.push_str("]\n    }\n");
    out
}
