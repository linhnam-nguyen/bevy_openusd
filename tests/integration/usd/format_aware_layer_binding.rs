//! Integration and contract tests for format-aware logical layer binding and
//! explicit canonical USDA writing.
//!
//! Verifies that digest-verified and equivalence-qualified binary crate backing
//! preserves canonical `.usda` logical identity, relative asset anchors, source
//! proofs, authoring and undo/redo synchronization, per-registry admission and
//! fallback behavior, external-edit replacement, reload consistency, and UTF-8
//! USDA save semantics across multi-layer scenes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use bevy::asset::Assets;
use bevy::prelude::{App, Mesh, StandardMaterial, Transform, Vec3};
use openusd::ar::{
    Asset, AssetBuffer, DefaultResolver, ResolvedPath, Resolver, SharedBuffer,
    join_package_relative_path,
};
use openusd::gf::Vec3d;
use openusd::sdf::{AssetPath, LayerHandle, TimeSampleMap};
use openusd::usd::{InitialLoadSet, PrimPredicate, Stage};
use openusd::usda;
use openusd::usdc::CrateWriter;
use openusd::vt::Value;
use tempfile::TempDir;
use usd_bevy::UsdPlugin;
use usd_bevy::authoring::{EditHistory, save_stage_as, set_attribute};
use usd_bevy::live::{
    BINARY_BACKING_RECIPE_ID, BinaryBackingAdmission, DEFAULT_MAX_BINARY_LAYER_BYTES, LiveStage,
    LiveStagePlugin, PathStore, PreparedDocumentSource, PrimEntities, QualifiedBinaryBacking,
    RegistryBinaryAdmission,
};

const USDC_MAGIC: &[u8] = b"PXR-USDC";
const USDA_HEADER: &[u8] = b"#usda 1.0";

const ROOT_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" (
    prepend references = @./assembly.usda@
)
{
    double3 xformOp:translate = (0, 0, 0)
    uniform token[] xformOpOrder = ["xformOp:translate"]
    asset userProperties:albedo = @./textures/albedo.bin@
    custom string bim:tag = "initial-tag"
}
"#;

const ASSEMBLY_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Assembly"
)

def Xform "Assembly"
{
    custom double motion:offset.timeSamples = {
        0: 0.0,
        10: 2.5,
    }

    def Mesh "FrameMesh"
    {
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0, 1, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1), (0, 0, 1)]
    }

    def Xform "Detail" (
        prepend payload = @./detail.usda@
    )
    {
    }
}
"#;

const DETAIL_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Detail"
)

def Xform "Detail"
{
    asset userProperties:detailMap = @./textures/detail.bin@

    def Mesh "DetailMesh"
    {
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(0, 0, 0), (0.5, 0, 0), (0, 0.5, 0)]
        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1)]
    }
}
"#;

const ALBEDO_BYTES: &[u8] = b"deterministic-albedo-payload-v1";
const DETAIL_TEXTURE_BYTES: &[u8] = b"deterministic-detail-payload-v1";

struct MultiLayerFixture {
    dir: TempDir,
    root_path: PathBuf,
    assembly_path: PathBuf,
    detail_path: PathBuf,
    albedo_path: PathBuf,
    detail_texture_path: PathBuf,
    root_bytes: Vec<u8>,
    assembly_bytes: Vec<u8>,
    detail_bytes: Vec<u8>,
}

impl MultiLayerFixture {
    fn create() -> Self {
        let dir = tempfile::tempdir().expect("create fixture temp dir");
        let textures_dir = dir.path().join("textures");
        fs::create_dir_all(&textures_dir).expect("create textures dir");

        let root_path = dir.path().join("root.usda");
        let assembly_path = dir.path().join("assembly.usda");
        let detail_path = dir.path().join("detail.usda");
        let albedo_path = textures_dir.join("albedo.bin");
        let detail_texture_path = textures_dir.join("detail.bin");

        let root_bytes = ROOT_USDA.as_bytes().to_vec();
        let assembly_bytes = ASSEMBLY_USDA.as_bytes().to_vec();
        let detail_bytes = DETAIL_USDA.as_bytes().to_vec();

        fs::write(&root_path, &root_bytes).expect("write root.usda");
        fs::write(&assembly_path, &assembly_bytes).expect("write assembly.usda");
        fs::write(&detail_path, &detail_bytes).expect("write detail.usda");
        fs::write(&albedo_path, ALBEDO_BYTES).expect("write albedo.bin");
        fs::write(&detail_texture_path, DETAIL_TEXTURE_BYTES).expect("write detail.bin");

        Self {
            dir,
            root_path: fs::canonicalize(&root_path).expect("canonicalize root.usda"),
            assembly_path: fs::canonicalize(&assembly_path).expect("canonicalize assembly.usda"),
            detail_path: fs::canonicalize(&detail_path).expect("canonicalize detail.usda"),
            albedo_path: fs::canonicalize(&albedo_path).expect("canonicalize albedo.bin"),
            detail_texture_path: fs::canonicalize(&detail_texture_path)
                .expect("canonicalize detail.bin"),
            root_bytes,
            assembly_bytes,
            detail_bytes,
        }
    }

    fn qualified_backing(&self) -> QualifiedBinaryBacking {
        let mut backing = QualifiedBinaryBacking::from_canonical_usda_layer_bounded(
            &self.root_path,
            &self.root_bytes,
            DEFAULT_MAX_BINARY_LAYER_BYTES,
        )
        .expect("encode and qualify root binary backing");
        backing
            .encode_and_qualify_usda_layer_bounded(
                &self.assembly_path,
                &self.assembly_bytes,
                DEFAULT_MAX_BINARY_LAYER_BYTES,
            )
            .expect("encode and qualify assembly binary backing");
        backing
            .encode_and_qualify_usda_layer_bounded(
                &self.detail_path,
                &self.detail_bytes,
                DEFAULT_MAX_BINARY_LAYER_BYTES,
            )
            .expect("encode and qualify detail binary backing");
        backing
    }

    fn layer_keys(&self) -> BTreeSet<PathBuf> {
        [
            normalized_path_key(&self.root_path),
            normalized_path_key(&self.assembly_path),
            normalized_path_key(&self.detail_path),
        ]
        .into_iter()
        .collect()
    }
}

fn open_backed_live_stage(
    root_path: &Path,
    project_root: Option<&Path>,
    backing: QualifiedBinaryBacking,
) -> LiveStage {
    let prepared =
        PreparedDocumentSource::capture(root_path).expect("capture prepared document source");
    LiveStage::open_prepared_document_with_binary_backing(
        root_path,
        prepared,
        project_root,
        backing,
    )
    .expect("open prepared binary-backed document")
}

#[derive(Debug, PartialEq)]
struct MeshSnapshot {
    points: Option<Value>,
    face_vertex_counts: Option<Value>,
    face_vertex_indices: Option<Value>,
}

#[derive(Debug, PartialEq)]
struct StageSnapshot {
    prim_paths: BTreeSet<String>,
    frame_mesh: MeshSnapshot,
    detail_mesh: MeshSnapshot,
    motion_samples: Option<TimeSampleMap>,
    bim_tag: Option<String>,
    albedo_asset: Option<AssetPath>,
    detail_asset: Option<AssetPath>,
}

fn encode_usda_to_usdc(usda_bytes: &[u8]) -> SharedBuffer {
    let text = std::str::from_utf8(usda_bytes).expect("valid UTF-8 USDA fixture");
    let data = usda::parse(text).expect("parse canonical USDA fixture");
    let mut out = Vec::new();
    CrateWriter::write(&data, &mut Cursor::new(&mut out)).expect("encode USDC crate");
    assert!(
        out.starts_with(USDC_MAGIC),
        "encoded crate must begin with USDC magic"
    );
    SharedBuffer::new(out)
}

fn external_branch_root_usda(tag: &str, child_name: &str) -> String {
    format!(
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" (
    prepend references = @./assembly.usda@
)
{{
    double3 xformOp:translate = (0, 0, 0)
    uniform token[] xformOpOrder = ["xformOp:translate"]
    asset userProperties:albedo = @./textures/albedo.bin@
    custom string bim:tag = "{tag}"

    def Xform "{child_name}"
    {{
    }}
}}
"#
    )
}

fn normalized_path_key(path: &Path) -> PathBuf {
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

fn collect_prim_paths(stage: &Stage) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    stage
        .traverse(PrimPredicate::ALL, |path| {
            paths.insert(path.as_str().to_owned());
        })
        .expect("traverse stage prims");
    paths
}

fn snapshot_mesh(stage: &Stage, prim_path: &str) -> MeshSnapshot {
    let prim = stage.prim(prim_path).expect("lookup mesh prim");
    MeshSnapshot {
        points: prim
            .attribute("points")
            .get::<Value>()
            .expect("read mesh points"),
        face_vertex_counts: prim
            .attribute("faceVertexCounts")
            .get::<Value>()
            .expect("read mesh faceVertexCounts"),
        face_vertex_indices: prim
            .attribute("faceVertexIndices")
            .get::<Value>()
            .expect("read mesh faceVertexIndices"),
    }
}

fn snapshot_stage(stage: &Stage) -> StageSnapshot {
    let world = stage.prim("/World").expect("lookup /World");
    let detail = stage.prim("/World/Detail").expect("lookup /World/Detail");
    StageSnapshot {
        prim_paths: collect_prim_paths(stage),
        frame_mesh: snapshot_mesh(stage, "/World/FrameMesh"),
        detail_mesh: snapshot_mesh(stage, "/World/Detail/DetailMesh"),
        motion_samples: world
            .attribute("motion:offset")
            .time_samples()
            .expect("read motion:offset timeSamples"),
        bim_tag: world
            .attribute("bim:tag")
            .get::<String>()
            .expect("read bim:tag"),
        albedo_asset: world
            .attribute("userProperties:albedo")
            .get::<AssetPath>()
            .expect("read userProperties:albedo"),
        detail_asset: detail
            .attribute("userProperties:detailMap")
            .get::<AssetPath>()
            .expect("read userProperties:detailMap"),
    }
}

fn assert_registry_admitted(
    registry: &RegistryBinaryAdmission,
    expected: &BTreeSet<PathBuf>,
    label: &str,
) {
    assert_eq!(
        &registry.admitted, expected,
        "{label}: unexpected admitted layer set"
    );
    assert!(
        registry.fallback_reasons.is_empty(),
        "{label}: unexpected fallback reasons: {:?}",
        registry.fallback_reasons
    );
}

fn assert_both_registries_admitted(
    admission: &BinaryBackingAdmission,
    expected: &BTreeSet<PathBuf>,
    label: &str,
) {
    assert_registry_admitted(
        &admission.canonical,
        expected,
        &format!("{label} canonical"),
    );
    assert_registry_admitted(&admission.visual, expected, &format!("{label} visual"));
}

fn assert_backing_metadata(backing: &QualifiedBinaryBacking, path: &Path, canonical_bytes: &[u8]) {
    let layer = backing
        .layer(path)
        .unwrap_or_else(|| panic!("expected qualified backing metadata for {}", path.display()));
    assert_eq!(layer.recipe_id(), BINARY_BACKING_RECIPE_ID);
    assert_eq!(
        layer.canonical_blake3(),
        *blake3::hash(canonical_bytes).as_bytes()
    );
    assert!(layer.byte_len() > USDC_MAGIC.len());
}

fn build_live_app(live: LiveStage) -> App {
    let mut app = App::new();
    app.add_plugins(UsdPlugin);
    app.add_plugins(LiveStagePlugin);
    app.init_resource::<Assets<Mesh>>();
    app.init_resource::<Assets<StandardMaterial>>();
    app.world_mut().insert_non_send(live);
    app
}

fn projected_translation(app: &App, prim_path: &str) -> Vec3 {
    let entity = app
        .world()
        .resource::<PrimEntities>()
        .entity(app.world().resource::<PathStore>(), prim_path)
        .unwrap_or_else(|| panic!("expected projected Bevy entity for {prim_path}"));
    app.world()
        .get::<Transform>(entity)
        .unwrap_or_else(|| panic!("expected Transform component on {prim_path}"))
        .translation
}

fn assert_utf8_usda_bytes(path: &Path, expected_tag: &str) -> String {
    let bytes = fs::read(path).expect("read saved USDA file");
    assert!(
        bytes.starts_with(USDA_HEADER),
        "expected UTF-8 USDA header in {}, found prefix {:?}",
        path.display(),
        &bytes[..bytes.len().min(16)]
    );
    assert!(
        !bytes.starts_with(USDC_MAGIC),
        "canonical USDA output must never start with USDC magic: {}",
        path.display()
    );
    let text = String::from_utf8(bytes).expect("saved USDA must be valid UTF-8");
    assert!(
        text.contains(expected_tag),
        "saved USDA {} must contain {expected_tag:?}",
        path.display()
    );
    text
}

fn assert_reopened_stage_has_tag(path: &Path, expected_tag: &str) {
    let path_str = path.to_str().expect("UTF-8 stage path");
    let reopened = Stage::open(path_str).expect("reopen written stage");
    assert!(
        reopened.composition_errors().is_empty(),
        "reopened stage has composition errors: {:?}",
        reopened.composition_errors()
    );
    let tag = reopened
        .prim("/World")
        .expect("lookup /World on reopened stage")
        .attribute("bim:tag")
        .get::<String>()
        .expect("read bim:tag on reopened stage");
    assert_eq!(tag.as_deref(), Some(expected_tag));
}

fn blake3_file_digest(path: &Path) -> Option<[u8; 32]> {
    let bytes = fs::read(path).ok()?;
    Some(*blake3::hash(&bytes).as_bytes())
}

/// Custom resolver that serves raw binary USDC bytes for a `.usda` path via
/// `open_asset` while leaving `open_layer_cache` at the default `None`.
struct RawUsdcUnderUsdaResolver {
    inner: DefaultResolver,
    target_path: PathBuf,
    raw_usdc: SharedBuffer,
}

impl Resolver for RawUsdcUnderUsdaResolver {
    fn create_identifier(&self, asset_path: &str, anchor: Option<&ResolvedPath>) -> String {
        self.inner.create_identifier(asset_path, anchor)
    }

    fn resolve(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.inner.resolve(asset_path)
    }

    fn resolve_for_new_asset(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.inner.resolve_for_new_asset(asset_path)
    }

    fn open_asset(&self, resolved_path: &ResolvedPath) -> io::Result<Box<dyn Asset>> {
        if normalized_path_key(resolved_path.as_ref()) == self.target_path {
            return Ok(Box::new(Cursor::new(AssetBuffer::Shared(
                self.raw_usdc.clone(),
            ))));
        }
        self.inner.open_asset(resolved_path)
    }

    fn uri_schemes(&self) -> &[&str] {
        self.inner.uri_schemes()
    }

    fn is_context_dependent_path(&self, asset_path: &str) -> bool {
        self.inner.is_context_dependent_path(asset_path)
    }

    fn in_memory_identifier<'a>(&self, asset_path: &'a str) -> Cow<'a, str> {
        self.inner.in_memory_identifier(asset_path)
    }

    fn modification_timestamp(
        &self,
        asset_path: &str,
        resolved_path: &ResolvedPath,
    ) -> Option<SystemTime> {
        self.inner.modification_timestamp(asset_path, resolved_path)
    }

    fn identity(&self) -> String {
        "test:raw-usdc-under-usda".to_owned()
    }

    fn cache_id(&self) -> Option<u64> {
        self.inner.cache_id()
    }
}

/// Custom resolver that supplies binary crate buffers through `open_layer_cache`
/// only when the current on-disk `.usda` file matches the recorded BLAKE3 digest.
struct DigestCheckedCacheResolver {
    inner: DefaultResolver,
    entries: Arc<BTreeMap<PathBuf, ([u8; 32], SharedBuffer)>>,
    cache_hits: Arc<AtomicUsize>,
}

impl Resolver for DigestCheckedCacheResolver {
    fn create_identifier(&self, asset_path: &str, anchor: Option<&ResolvedPath>) -> String {
        self.inner.create_identifier(asset_path, anchor)
    }

    fn resolve(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.inner.resolve(asset_path)
    }

    fn resolve_for_new_asset(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.inner.resolve_for_new_asset(asset_path)
    }

    fn open_asset(&self, resolved_path: &ResolvedPath) -> io::Result<Box<dyn Asset>> {
        self.inner.open_asset(resolved_path)
    }

    fn uri_schemes(&self) -> &[&str] {
        self.inner.uri_schemes()
    }

    fn is_context_dependent_path(&self, asset_path: &str) -> bool {
        self.inner.is_context_dependent_path(asset_path)
    }

    fn in_memory_identifier<'a>(&self, asset_path: &'a str) -> Cow<'a, str> {
        self.inner.in_memory_identifier(asset_path)
    }

    fn modification_timestamp(
        &self,
        asset_path: &str,
        resolved_path: &ResolvedPath,
    ) -> Option<SystemTime> {
        self.inner.modification_timestamp(asset_path, resolved_path)
    }

    fn identity(&self) -> String {
        "test:digest-checked-layer-cache".to_owned()
    }

    fn open_layer_cache(&self, resolved_path: &ResolvedPath) -> Option<AssetBuffer> {
        let key = normalized_path_key(resolved_path.as_ref());
        let (expected_digest, usdc_bytes) = self.entries.get(&key)?;
        let current_digest = blake3_file_digest(resolved_path.as_ref())?;
        if current_digest != *expected_digest {
            return None;
        }
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
        Some(AssetBuffer::Shared(usdc_bytes.clone()))
    }

    fn cache_id(&self) -> Option<u64> {
        self.inner.cache_id()
    }
}

#[test]
fn raw_usdc_bytes_under_usda_extension_without_cache_seam_fail_explicitly() {
    let fixture = MultiLayerFixture::create();
    let raw_usdc = encode_usda_to_usdc(&fixture.root_bytes);

    let misnamed_path = fixture.dir.path().join("misnamed.usda");
    fs::write(&misnamed_path, raw_usdc.as_ref()).expect("write misnamed.usda");
    let misnamed_str = misnamed_path.to_str().expect("UTF-8 misnamed path");
    assert!(
        Stage::open(misnamed_str).is_err(),
        "opening raw USDC bytes from a .usda file must fail explicitly"
    );

    let resolver = RawUsdcUnderUsdaResolver {
        inner: DefaultResolver::new(),
        target_path: normalized_path_key(&fixture.root_path),
        raw_usdc,
    };
    let root_str = fixture.root_path.to_str().expect("UTF-8 root path");
    assert!(
        Stage::builder().resolver(resolver).open(root_str).is_err(),
        "serving raw USDC bytes via open_asset for a .usda path without open_layer_cache must fail"
    );
}

#[test]
fn binary_backed_usda_preserves_logical_identity_anchor_and_relative_assets() {
    let fixture = MultiLayerFixture::create();
    let backing = fixture.qualified_backing();
    assert_eq!(backing.len(), 3);
    assert_backing_metadata(&backing, &fixture.root_path, &fixture.root_bytes);
    assert_backing_metadata(&backing, &fixture.assembly_path, &fixture.assembly_bytes);
    assert_backing_metadata(&backing, &fixture.detail_path, &fixture.detail_bytes);

    let baseline = LiveStage::open_document(&fixture.root_path).expect("open canonical baseline");
    assert!(
        baseline.binary_backing_admission().is_none(),
        "canonical baseline open must not report binary backing admission"
    );
    let baseline_snapshot = snapshot_stage(&baseline.stage);
    let baseline_root_id = baseline.stage.root_layer().identifier().to_owned();
    let baseline_root_resolved = baseline
        .stage
        .root_layer()
        .resolved_path()
        .expect("baseline root resolved path")
        .to_owned();
    let baseline_layers = baseline.stage.layer_identifiers();
    let baseline_root_bytes = baseline
        .opened_root_bytes()
        .expect("baseline opened root bytes");
    let baseline_source_files = baseline
        .opened_source_files()
        .expect("baseline opened source files");
    assert!(baseline_source_files.contains_key(&fixture.albedo_path));
    assert!(baseline_source_files.contains_key(&fixture.detail_texture_path));

    let owned = open_backed_live_stage(&fixture.root_path, None, backing.clone());
    let project_mapped = open_backed_live_stage(
        &fixture.root_path,
        Some(fixture.dir.path()),
        backing.clone(),
    );
    let prepared = PreparedDocumentSource::capture(&fixture.root_path)
        .expect("capture prepared document source");
    let prepared_backed = LiveStage::open_prepared_document_with_binary_backing(
        &fixture.root_path,
        prepared,
        Some(fixture.dir.path()),
        backing,
    )
    .expect("open prepared binary-backed document");

    let expected_admitted = fixture.layer_keys();

    for (label, live) in [
        ("owned", &owned),
        ("project_mapped", &project_mapped),
        ("prepared", &prepared_backed),
    ] {
        let admission = live
            .binary_backing_admission()
            .unwrap_or_else(|| panic!("{label}: expected binary backing admission report"));
        assert_both_registries_admitted(&admission, &expected_admitted, label);

        let root_layer = live.stage.root_layer();
        assert!(
            !root_layer.is_anonymous(),
            "{label}: root must not be anonymous"
        );
        assert_eq!(
            root_layer.identifier(),
            baseline_root_id,
            "{label}: logical identifier must stay canonical .usda"
        );
        assert_eq!(
            root_layer.resolved_path(),
            Some(baseline_root_resolved.as_str()),
            "{label}: resolved anchor must stay canonical .usda"
        );
        assert!(
            root_layer.identifier().ends_with(".usda"),
            "{label}: identifier must end with .usda"
        );
        assert_eq!(
            live.stage.layer_identifiers(),
            baseline_layers,
            "{label}: every layer must keep its canonical .usda logical identifier"
        );

        let opened_root = live
            .opened_root_bytes()
            .unwrap_or_else(|| panic!("{label}: missing opened root bytes"));
        assert!(
            opened_root.as_ref().starts_with(USDA_HEADER),
            "{label}: opened root bytes must remain canonical USDA"
        );
        assert!(
            !opened_root.as_ref().starts_with(USDC_MAGIC),
            "{label}: opened root bytes must not be USDC"
        );
        assert_eq!(
            opened_root.as_ref(),
            baseline_root_bytes.as_ref(),
            "{label}: opened root bytes must equal baseline"
        );

        let proof = live
            .opened_source_proof()
            .unwrap_or_else(|err| panic!("{label}: source proof failed: {err:#}"));
        proof
            .fingerprint()
            .validate_current(&fixture.root_path)
            .unwrap_or_else(|err| panic!("{label}: fingerprint validation failed: {err:#}"));

        let source_files = live
            .opened_source_files()
            .unwrap_or_else(|| panic!("{label}: missing opened source files"));
        assert_eq!(
            source_files.keys().collect::<BTreeSet<_>>(),
            baseline_source_files.keys().collect::<BTreeSet<_>>(),
            "{label}: opened source file set must match baseline"
        );
        assert_eq!(
            source_files.get(&fixture.albedo_path).map(|b| b.as_ref()),
            Some(ALBEDO_BYTES),
            "{label}: albedo texture bytes must match"
        );
        assert_eq!(
            source_files
                .get(&fixture.detail_texture_path)
                .map(|b| b.as_ref()),
            Some(DETAIL_TEXTURE_BYTES),
            "{label}: detail texture bytes must match"
        );

        assert_eq!(
            snapshot_stage(&live.stage),
            baseline_snapshot,
            "{label}: composed semantics must match canonical baseline"
        );
    }
}

#[test]
fn invalid_and_mismatched_candidates_are_rejected_at_qualification() {
    let fixture = MultiLayerFixture::create();
    let baseline = LiveStage::open_document(&fixture.root_path).expect("open canonical baseline");
    let baseline_snapshot = snapshot_stage(&baseline.stage);
    let mut backing = QualifiedBinaryBacking::new();

    // Valid USDC crates that diverge semantically from canonical USDA bytes.
    let different_tag_root = ROOT_USDA.replace("initial-tag", "tampered-tag");
    assert!(
        backing
            .qualify_candidate_layer(
                &fixture.root_path,
                &fixture.root_bytes,
                encode_usda_to_usdc(different_tag_root.as_bytes()),
            )
            .is_err(),
        "valid crate with a different bim:tag must be rejected"
    );

    let mutated_points_assembly = ASSEMBLY_USDA.replace("(1, 1, 0)", "(9, 1, 0)");
    assert!(
        backing
            .qualify_candidate_layer(
                &fixture.assembly_path,
                &fixture.assembly_bytes,
                encode_usda_to_usdc(mutated_points_assembly.as_bytes()),
            )
            .is_err(),
        "valid crate with mutated mesh points must be rejected"
    );

    let mutated_samples_assembly = ASSEMBLY_USDA.replace("10: 2.5", "10: 9.5");
    assert!(
        backing
            .qualify_candidate_layer(
                &fixture.assembly_path,
                &fixture.assembly_bytes,
                encode_usda_to_usdc(mutated_samples_assembly.as_bytes()),
            )
            .is_err(),
        "valid crate with mutated timeSamples must be rejected"
    );

    let missing_spec_detail = r#"#usda 1.0
(
    defaultPrim = "Detail"
)

def Xform "Detail"
{
    asset userProperties:detailMap = @./textures/detail.bin@
}
"#;
    assert!(
        backing
            .qualify_candidate_layer(
                &fixture.detail_path,
                &fixture.detail_bytes,
                encode_usda_to_usdc(missing_spec_detail.as_bytes()),
            )
            .is_err(),
        "valid crate with a missing prim spec must be rejected"
    );

    // Order-only permutations of `propertyChildren` and `variantChildren` must fail qualification.
    let reordered_root_props = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" (
    prepend references = @./assembly.usda@
)
{
    custom string bim:tag = "initial-tag"
    asset userProperties:albedo = @./textures/albedo.bin@
    double3 xformOp:translate = (0, 0, 0)
    uniform token[] xformOpOrder = ["xformOp:translate"]
}
"#;
    assert!(
        backing
            .qualify_candidate_layer(
                &fixture.root_path,
                &fixture.root_bytes,
                encode_usda_to_usdc(reordered_root_props.as_bytes()),
            )
            .is_err(),
        "valid crate with reordered propertyChildren must be rejected"
    );

    let variant_lh = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" (
    variants = {
        string lod = "high"
    }
    prepend variantSets = "lod"
)
{
    variantSet "lod" = {
        "low" {
            string bim:detail = "coarse"
        }
        "high" {
            string bim:detail = "fine"
        }
    }
}
"#;
    let variant_hl = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" (
    variants = {
        string lod = "high"
    }
    prepend variantSets = "lod"
)
{
    variantSet "lod" = {
        "high" {
            string bim:detail = "fine"
        }
        "low" {
            string bim:detail = "coarse"
        }
    }
}
"#;
    let variant_path = fixture.dir.path().join("variant_order.usda");
    fs::write(&variant_path, variant_lh.as_bytes()).expect("write variant_order.usda");
    assert!(
        backing
            .qualify_candidate_layer(
                &variant_path,
                variant_lh.as_bytes(),
                encode_usda_to_usdc(variant_hl.as_bytes()),
            )
            .is_err(),
        "valid crate with reordered variantChildren must be rejected"
    );

    // Corrupt, empty, and non-USDC payloads.
    for (label, payload) in [
        (
            "corrupt truncated crate",
            SharedBuffer::new(b"PXR-USDC\x00\x00\x00\x00corrupt-payload".to_vec()),
        ),
        ("empty buffer", SharedBuffer::new(Vec::new())),
        ("non-USDC text", SharedBuffer::new(b"#usda 1.0\n".to_vec())),
    ] {
        assert!(
            backing
                .qualify_candidate_layer(&fixture.root_path, &fixture.root_bytes, payload)
                .is_err(),
            "{label} must be rejected at qualification"
        );
    }

    // Non-.usda paths and package-relative paths must be rejected by both entry points.
    let valid_root_crate = encode_usda_to_usdc(&fixture.root_bytes);
    let archive_path = fixture.dir.path().join("archive.usdz");
    let package_relative = PathBuf::from(join_package_relative_path(
        archive_path.to_str().expect("UTF-8 archive path"),
        "inner.usda",
    ));
    let invalid_paths = [
        fixture.dir.path().join("layer.usdc"),
        fixture.dir.path().join("layer.usd"),
        fixture.dir.path().join("layer.txt"),
        package_relative,
    ];
    for invalid_path in &invalid_paths {
        assert!(
            backing
                .qualify_candidate_layer(
                    invalid_path,
                    &fixture.root_bytes,
                    valid_root_crate.clone(),
                )
                .is_err(),
            "qualify_candidate_layer must reject {}",
            invalid_path.display()
        );
        assert!(
            backing
                .encode_and_qualify_usda_layer_bounded(
                    invalid_path,
                    &fixture.root_bytes,
                    DEFAULT_MAX_BINARY_LAYER_BYTES,
                )
                .is_err(),
            "encode_and_qualify_usda_layer_bounded must reject {}",
            invalid_path.display()
        );
    }

    assert!(
        backing.is_empty(),
        "no rejected candidate may be inserted into QualifiedBinaryBacking"
    );
    assert!(backing.layer(&fixture.root_path).is_none());
    assert!(backing.layer(&fixture.assembly_path).is_none());
    assert!(backing.layer(&fixture.detail_path).is_none());

    let live = open_backed_live_stage(&fixture.root_path, None, backing);
    let admission = live
        .binary_backing_admission()
        .expect("admission report must be present");
    assert!(admission.canonical.admitted.is_empty());
    assert!(admission.visual.admitted.is_empty());
    assert_eq!(snapshot_stage(&live.stage), baseline_snapshot);
}

#[test]
fn stale_qualified_backing_after_external_disk_edit_falls_back_to_canonical_usda() {
    let fixture = MultiLayerFixture::create();
    let backing = fixture.qualified_backing();
    assert_eq!(backing.len(), 3);

    let updated_root = external_branch_root_usda("disk-updated-tag", "DiskUpdatedNode");
    fs::write(&fixture.root_path, updated_root.as_bytes()).expect("update root.usda on disk");
    let updated_assembly = ASSEMBLY_USDA.replace(
        "def Xform \"Detail\"",
        "def Xform \"UpdatedAssemblyNode\" {}\n\n    def Xform \"Detail\"",
    );
    fs::write(&fixture.assembly_path, updated_assembly.as_bytes())
        .expect("update assembly.usda on disk");

    let live = open_backed_live_stage(&fixture.root_path, None, backing);
    assert!(
        live.stage.composition_errors().is_empty(),
        "fallback composition must succeed with zero errors: {:?}",
        live.stage.composition_errors()
    );

    let root_key = normalized_path_key(&fixture.root_path);
    let assembly_key = normalized_path_key(&fixture.assembly_path);
    let detail_key = normalized_path_key(&fixture.detail_path);

    let admission = live
        .binary_backing_admission()
        .expect("admission report must be present");
    for (label, registry) in [
        ("canonical", &admission.canonical),
        ("visual", &admission.visual),
    ] {
        assert_eq!(
            registry.fallback_reasons.get(&root_key).map(String::as_str),
            Some("source_proof_digest_mismatch"),
            "{label}: stale root layer must fall back with source_proof_digest_mismatch"
        );
        assert_eq!(
            registry
                .fallback_reasons
                .get(&assembly_key)
                .map(String::as_str),
            Some("source_proof_digest_mismatch"),
            "{label}: stale assembly layer must fall back with source_proof_digest_mismatch"
        );
        assert!(
            !registry.admitted.contains(&root_key),
            "{label}: stale root layer must not be admitted"
        );
        assert!(
            !registry.admitted.contains(&assembly_key),
            "{label}: stale assembly layer must not be admitted"
        );
        assert!(
            registry.admitted.contains(&detail_key),
            "{label}: untouched detail layer must remain admitted"
        );
    }

    let prim_paths = collect_prim_paths(&live.stage);
    assert!(
        prim_paths.contains("/World/DiskUpdatedNode"),
        "composed stage must reflect new root.usda prim"
    );
    assert!(
        prim_paths.contains("/World/UpdatedAssemblyNode"),
        "composed stage must reflect new assembly.usda prim"
    );
    assert_eq!(
        live.stage
            .prim("/World")
            .expect("lookup /World")
            .attribute("bim:tag")
            .get::<String>()
            .expect("read updated bim:tag")
            .as_deref(),
        Some("disk-updated-tag")
    );
}

#[test]
fn single_property_edit_on_binary_backed_stage_synchronizes_visual_and_preserves_untouched_layers()
{
    let fixture = MultiLayerFixture::create();
    let live = open_backed_live_stage(&fixture.root_path, None, fixture.qualified_backing());

    let initial_root_id = live.stage.root_layer().identifier().to_owned();
    let initial_root_resolved = live
        .stage
        .root_layer()
        .resolved_path()
        .expect("root resolved path")
        .to_owned();
    let baseline_frame_mesh = snapshot_mesh(&live.stage, "/World/FrameMesh");
    let baseline_detail_mesh = snapshot_mesh(&live.stage, "/World/Detail/DetailMesh");
    let all_keys = fixture.layer_keys();
    let root_key = normalized_path_key(&fixture.root_path);
    let assembly_key = normalized_path_key(&fixture.assembly_path);
    let detail_key = normalized_path_key(&fixture.detail_path);

    let mut app = build_live_app(live);
    app.update();
    assert_eq!(
        projected_translation(&app, "/World"),
        Vec3::ZERO,
        "initial projected /World translation must match authored origin"
    );

    let mut history = EditHistory::default();
    let target_translation = Vec3::new(3.0, 4.0, 5.0);
    let (gen_before, ctx_before) = {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage installed");
        let gen_before = live.authoring_generation();
        let ctx_before = live.visual_context_id();

        history
            .set_attr(
                &live.stage,
                "/World",
                "bim:tag",
                "string",
                Value::String("edited-tag".to_owned()),
            )
            .expect("edit bim:tag via EditHistory");
        history
            .set_attr(
                &live.stage,
                "/World",
                "xformOp:translate",
                "double3",
                Value::Vec3d(Vec3d::from([3.0, 4.0, 5.0])),
            )
            .expect("edit xformOp:translate via EditHistory");

        assert!(
            live.stage
                .root_layer()
                .try_borrow()
                .expect("borrow root layer")
                .is_dirty(),
            "root layer must be marked dirty after edits"
        );
        assert!(live.has_changes(), "live stage must queue the edit notices");
        assert!(
            live.authoring_generation() > gen_before,
            "authoring generation must advance synchronously on edit"
        );
        assert!(
            !live.snapshot_persisted_changes().is_empty(),
            "persisted change snapshot must capture the edits"
        );
        (gen_before, ctx_before)
    };

    app.update();

    assert_eq!(
        projected_translation(&app, "/World"),
        target_translation,
        "projected Bevy Transform must reflect edited xformOp:translate"
    );
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage remains installed after update");
        assert!(live.authoring_generation() > gen_before);
        assert_ne!(
            live.visual_context_id(),
            ctx_before,
            "visual context id must advance after synchronization"
        );
        assert_eq!(
            live.stage
                .prim("/World")
                .expect("lookup /World")
                .attribute("bim:tag")
                .get::<String>()
                .expect("read updated bim:tag")
                .as_deref(),
            Some("edited-tag")
        );
        let admission = live
            .binary_backing_admission()
            .expect("binary backing admission must be present after sync");
        assert_registry_admitted(&admission.canonical, &all_keys, "after edit canonical");
        assert_eq!(
            admission
                .visual
                .fallback_reasons
                .get(&root_key)
                .map(String::as_str),
            Some("dirty_revision_override"),
            "edited root layer must override binary backing in visual registry"
        );
        assert!(
            !admission.visual.admitted.contains(&root_key),
            "dirty root layer must not remain admitted in visual registry"
        );
        assert!(
            admission.visual.admitted.contains(&assembly_key),
            "untouched assembly layer must remain binary-admitted in visual registry"
        );
        assert!(
            admission.visual.admitted.contains(&detail_key),
            "untouched detail layer must remain binary-admitted in visual registry"
        );
        assert_eq!(
            snapshot_mesh(&live.stage, "/World/FrameMesh"),
            baseline_frame_mesh,
            "untouched assembly mesh must stay identical"
        );
        assert_eq!(
            snapshot_mesh(&live.stage, "/World/Detail/DetailMesh"),
            baseline_detail_mesh,
            "untouched detail mesh must stay identical"
        );
    }

    // Undo both edits and verify canonical stage and Bevy visual World restore cleanly.
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage available for undo");
        assert!(
            history
                .undo(&live.stage)
                .expect("undo xformOp:translate edit")
        );
        assert!(history.undo(&live.stage).expect("undo bim:tag edit"));
    }
    app.update();

    assert_eq!(
        projected_translation(&app, "/World"),
        Vec3::ZERO,
        "undo must restore projected Bevy Transform to origin"
    );
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage available after undo");
        assert_eq!(
            live.stage
                .prim("/World")
                .expect("lookup /World")
                .attribute("bim:tag")
                .get::<String>()
                .expect("read restored bim:tag")
                .as_deref(),
            Some("initial-tag"),
            "undo must restore initial bim:tag on binary-backed stage"
        );
        assert_eq!(live.stage.root_layer().identifier(), initial_root_id);
        assert_eq!(
            live.stage.root_layer().resolved_path(),
            Some(initial_root_resolved.as_str())
        );
        assert!(!live.stage.root_layer().is_anonymous());
    }

    // Redo both edits and verify synchronized re-application.
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage available for redo");
        assert!(history.redo(&live.stage).expect("redo bim:tag edit"));
        assert!(
            history
                .redo(&live.stage)
                .expect("redo xformOp:translate edit")
        );
    }
    app.update();

    assert_eq!(
        projected_translation(&app, "/World"),
        target_translation,
        "redo must reapply projected Bevy Transform"
    );
    let live = app
        .world()
        .get_non_send::<LiveStage>()
        .expect("live stage available after redo");
    assert_eq!(
        live.stage
            .prim("/World")
            .expect("lookup /World")
            .attribute("bim:tag")
            .get::<String>()
            .expect("read redone bim:tag")
            .as_deref(),
        Some("edited-tag")
    );
}

#[test]
fn canonical_saves_and_save_as_write_utf8_usda_text_without_binary_contamination() {
    let fixture = MultiLayerFixture::create();
    let live = open_backed_live_stage(&fixture.root_path, None, fixture.qualified_backing());

    set_attribute(
        &live.stage,
        "/World",
        "bim:tag",
        "string",
        Value::String("saved-tag".to_owned()),
    )
    .expect("author saved-tag");

    // In-place save on the binary-backed canonical `.usda` root layer.
    live.stage
        .root_layer()
        .save()
        .expect("save canonical root layer in place");
    let saved_root_text = assert_utf8_usda_bytes(&fixture.root_path, "saved-tag");
    assert!(
        saved_root_text.contains("@./assembly.usda@"),
        "saved root must preserve relative @./assembly.usda@ reference"
    );
    assert!(
        saved_root_text.contains("@./textures/albedo.bin@"),
        "saved root must preserve relative @./textures/albedo.bin@ asset path"
    );
    assert!(
        usda::read_file(&fixture.root_path).is_ok(),
        "saved root must parse cleanly with usda::read_file"
    );

    // Unsupported extensions must be rejected without touching existing bytes.
    let sentinel = b"existing-destination-sentinel-bytes";
    for unsupported_name in ["reject.txt", "reject.foo", "reject_no_ext"] {
        let unsupported = fixture.dir.path().join(unsupported_name);
        fs::write(&unsupported, sentinel).expect("seed sentinel bytes");
        let unsupported_str = unsupported.to_str().expect("UTF-8 unsupported path");
        assert!(
            save_stage_as(&live.stage, unsupported_str).is_err(),
            "save_stage_as must refuse {unsupported_name}"
        );
        assert_eq!(
            fs::read(&unsupported).expect("read sentinel after rejected unsupported write"),
            sentinel,
            "rejected write must leave existing {unsupported_name} bytes unchanged"
        );
    }

    // Generic save_stage_as writes UTF-8 USDA text for both `.usd` and `.usda`.
    for text_name in ["generic_copy.usd", "generic_copy.usda"] {
        let copy_path = fixture.dir.path().join(text_name);
        save_stage_as(&live.stage, copy_path.to_str().expect("UTF-8 copy path"))
            .unwrap_or_else(|err| panic!("save_stage_as {text_name}: {err:#}"));
        assert_utf8_usda_bytes(&copy_path, "saved-tag");
        assert_reopened_stage_has_tag(&copy_path, "saved-tag");
    }

    // Explicit `.usdc` export continues to emit valid binary crate bytes.
    let usdc_copy = fixture.dir.path().join("explicit_export.usdc");
    save_stage_as(&live.stage, usdc_copy.to_str().expect("UTF-8 usdc path"))
        .expect("save_stage_as .usdc");
    let usdc_bytes = fs::read(&usdc_copy).expect("read exported .usdc");
    assert!(
        usdc_bytes.starts_with(USDC_MAGIC),
        "explicit .usdc export must begin with USDC magic"
    );
    assert_reopened_stage_has_tag(&usdc_copy, "saved-tag");
}

#[test]
fn failed_canonical_write_returns_error_and_retains_dirty_state() {
    let fixture = MultiLayerFixture::create();
    let live = open_backed_live_stage(&fixture.root_path, None, fixture.qualified_backing());

    set_attribute(
        &live.stage,
        "/World",
        "bim:tag",
        "string",
        Value::String("unsaved-edit".to_owned()),
    )
    .expect("author unsaved-edit");

    let persisted_before = live.snapshot_persisted_changes();
    assert!(!persisted_before.is_empty());
    assert!(
        live.stage
            .root_layer()
            .try_borrow()
            .expect("borrow root layer")
            .is_dirty()
    );

    let missing_parent = fixture.dir.path().join("does_not_exist").join("out.usda");
    let missing_parent_str = missing_parent.to_str().expect("UTF-8 missing parent path");
    assert!(save_stage_as(&live.stage, missing_parent_str).is_err());

    let dir_target = fixture.dir.path();
    let dir_target_str = dir_target.to_str().expect("UTF-8 dir path");
    assert!(save_stage_as(&live.stage, dir_target_str).is_err());

    let sentinel = b"preserve-existing-bytes-on-failure";
    for unsupported_name in ["bad.txt", "bad.foo", "bad_no_ext"] {
        let target = fixture.dir.path().join(unsupported_name);
        fs::write(&target, sentinel).expect("seed unsupported target sentinel");
        let target_str = target.to_str().expect("UTF-8 unsupported target path");
        assert!(save_stage_as(&live.stage, target_str).is_err());
        assert_eq!(
            fs::read(&target).expect("read unsupported target sentinel"),
            sentinel,
            "failed write must not modify existing {unsupported_name} destination"
        );
    }

    assert!(
        live.stage
            .root_layer()
            .try_borrow()
            .expect("borrow root layer after failed writes")
            .is_dirty(),
        "failed writes must keep root layer dirty"
    );
    assert_eq!(
        live.stage
            .prim("/World")
            .expect("lookup /World")
            .attribute("bim:tag")
            .get::<String>()
            .expect("read bim:tag")
            .as_deref(),
        Some("unsaved-edit"),
        "failed writes must preserve in-memory authored edit"
    );
    assert_eq!(
        live.snapshot_persisted_changes(),
        persisted_before,
        "failed writes must retain pending persisted change notices"
    );
}

#[test]
fn sealed_live_stage_external_edit_invalidates_source_proof_and_replaces_cleanly() {
    let fixture = MultiLayerFixture::create();
    let backing = fixture.qualified_backing();
    let mut live = open_backed_live_stage(&fixture.root_path, None, backing.clone());

    let proof = live
        .opened_source_proof()
        .expect("capture opened source proof")
        .fingerprint();
    let prepared = PreparedDocumentSource::capture(&fixture.root_path)
        .expect("capture prepared document source");
    let identity_before = live.stage_identity();
    let gen_before = live.authoring_generation();
    let root_id_before = live.stage.root_layer().identifier().to_owned();
    let root_resolved_before = live
        .stage
        .root_layer()
        .resolved_path()
        .expect("root resolved path")
        .to_owned();

    // Simulate an external edit / branch switch on disk.
    let updated_root = external_branch_root_usda("external-branch-tag", "ExternalBranchNode");
    fs::write(&fixture.root_path, updated_root.as_bytes()).expect("externally update root.usda");

    assert!(
        proof.validate_current(&fixture.root_path).is_err(),
        "detached source proof must reject externally modified root.usda"
    );
    assert!(
        LiveStage::open_prepared_document_with_binary_backing(
            &fixture.root_path,
            prepared,
            Some(fixture.dir.path()),
            backing.clone(),
        )
        .is_err(),
        "stale prepared document source must be rejected after external edit"
    );

    let fallback_live = open_backed_live_stage(&fixture.root_path, None, backing);
    let root_key = normalized_path_key(&fixture.root_path);
    let assembly_key = normalized_path_key(&fixture.assembly_path);
    let detail_key = normalized_path_key(&fixture.detail_path);
    let admission = fallback_live
        .binary_backing_admission()
        .expect("admission report must be present on fallback reopen");
    for (label, registry) in [
        ("canonical", &admission.canonical),
        ("visual", &admission.visual),
    ] {
        assert_eq!(
            registry.fallback_reasons.get(&root_key).map(String::as_str),
            Some("source_proof_digest_mismatch"),
            "{label}: externally edited root must report source_proof_digest_mismatch"
        );
        assert!(registry.admitted.contains(&assembly_key));
        assert!(registry.admitted.contains(&detail_key));
    }
    assert_eq!(
        fallback_live
            .stage
            .prim("/World")
            .expect("lookup /World")
            .attribute("bim:tag")
            .get::<String>()
            .expect("read updated bim:tag")
            .as_deref(),
        Some("external-branch-tag")
    );
    assert!(collect_prim_paths(&fallback_live.stage).contains("/World/ExternalBranchNode"));
    assert_eq!(
        fallback_live.stage.root_layer().identifier(),
        root_id_before
    );
    assert_eq!(
        fallback_live.stage.root_layer().resolved_path(),
        Some(root_resolved_before.as_str())
    );
    assert!(!fallback_live.stage.root_layer().is_anonymous());

    // Replace the existing sealed LiveStage session in place from updated disk source.
    live.replace_document(&fixture.root_path)
        .expect("replace_document after external edit");
    let identity_after = live.stage_identity();
    assert_eq!(
        identity_after.0, identity_before.0,
        "replace_document preserves live session id"
    );
    assert!(
        identity_after.1 > identity_before.1,
        "replace_document must advance stage generation"
    );
    assert!(
        live.authoring_generation() > gen_before,
        "replace_document must advance authoring generation"
    );
    assert_eq!(live.stage.root_layer().identifier(), root_id_before);
    assert_eq!(
        live.stage.root_layer().resolved_path(),
        Some(root_resolved_before.as_str())
    );
    assert!(!live.stage.root_layer().is_anonymous());
    assert_eq!(
        live.stage
            .prim("/World")
            .expect("lookup /World after replace")
            .attribute("bim:tag")
            .get::<String>()
            .expect("read bim:tag after replace")
            .as_deref(),
        Some("external-branch-tag")
    );
    assert!(collect_prim_paths(&live.stage).contains("/World/ExternalBranchNode"));

    live.stage
        .root_layer()
        .save()
        .expect("save replaced root layer back as canonical USDA");
    let saved_text = assert_utf8_usda_bytes(&fixture.root_path, "external-branch-tag");
    assert!(
        saved_text.contains("ExternalBranchNode"),
        "saved canonical USDA must include ExternalBranchNode"
    );
}

#[test]
fn reloading_binary_backed_layer_after_external_usda_edit_reflects_updated_source_and_preserves_usda_format()
 {
    let fixture = MultiLayerFixture::create();
    let mut cache_entries = BTreeMap::new();
    cache_entries.insert(
        normalized_path_key(&fixture.root_path),
        (
            *blake3::hash(&fixture.root_bytes).as_bytes(),
            encode_usda_to_usdc(&fixture.root_bytes),
        ),
    );
    cache_entries.insert(
        normalized_path_key(&fixture.assembly_path),
        (
            *blake3::hash(&fixture.assembly_bytes).as_bytes(),
            encode_usda_to_usdc(&fixture.assembly_bytes),
        ),
    );
    let cache_hits = Arc::new(AtomicUsize::new(0));
    let resolver = DigestCheckedCacheResolver {
        inner: DefaultResolver::new(),
        entries: Arc::new(cache_entries),
        cache_hits: Arc::clone(&cache_hits),
    };

    let root_str = fixture.root_path.to_str().expect("UTF-8 root path");
    let stage = Stage::builder()
        .resolver(resolver)
        .load(InitialLoadSet::LoadAll)
        .open(root_str)
        .expect("open binary-backed stage via resolver");
    // Traverse prims to compose referenced `assembly.usda` alongside `root.usda`.
    assert!(
        collect_prim_paths(&stage).contains("/World/FrameMesh"),
        "initial composition must resolve referenced assembly.usda"
    );
    assert!(
        cache_hits.load(Ordering::Relaxed) >= 2,
        "expected binary cache hits for root and assembly on initial open, got {}",
        cache_hits.load(Ordering::Relaxed)
    );

    let initial_root_id = stage.root_layer().identifier().to_owned();
    let initial_root_resolved = stage
        .root_layer()
        .resolved_path()
        .expect("root resolved path")
        .to_owned();
    assert!(!stage.root_layer().is_anonymous());
    assert!(initial_root_id.ends_with(".usda"));

    // External update on the root layer invalidates the digest-checked cache entry.
    let updated_root = external_branch_root_usda("external-branch-tag", "ExternalBranchNode");
    fs::write(&fixture.root_path, updated_root.as_bytes()).expect("externally modify root.usda");
    assert!(
        stage
            .root_layer()
            .reload(true)
            .expect("reload root layer after external edit"),
        "expected root layer reload to report true"
    );

    assert_eq!(
        stage.root_layer().identifier(),
        initial_root_id,
        "reloaded root layer must preserve canonical .usda identifier"
    );
    assert_eq!(
        stage.root_layer().resolved_path(),
        Some(initial_root_resolved.as_str()),
        "reloaded root layer must preserve canonical .usda resolved anchor"
    );
    assert!(!stage.root_layer().is_anonymous());
    assert_eq!(
        stage
            .prim("/World")
            .expect("lookup /World")
            .attribute("bim:tag")
            .get::<String>()
            .expect("read reloaded bim:tag")
            .as_deref(),
        Some("external-branch-tag")
    );
    assert!(
        collect_prim_paths(&stage).contains("/World/ExternalBranchNode"),
        "reloaded stage must expose /World/ExternalBranchNode"
    );

    stage.root_layer().save().expect("save reloaded root layer");
    assert_utf8_usda_bytes(&fixture.root_path, "external-branch-tag");

    // External update on a referenced `.usda` layer reloaded via `LayerHandle::reload_all`.
    let assembly_str = fixture.assembly_path.to_str().expect("UTF-8 assembly path");
    let assembly_handle = stage
        .layer(assembly_str)
        .expect("query assembly layer")
        .expect("assembly layer must be loaded");
    let initial_assembly_id = assembly_handle.identifier().to_owned();
    let initial_assembly_resolved = assembly_handle
        .resolved_path()
        .expect("assembly resolved path")
        .to_owned();

    let updated_assembly = format!(
        "{}\n",
        ASSEMBLY_USDA.replace(
            "def Xform \"Detail\"",
            "def Xform \"ReloadedAssemblyChild\" {}\n\n    def Xform \"Detail\"",
        )
    );
    fs::write(&fixture.assembly_path, updated_assembly.as_bytes())
        .expect("externally modify assembly.usda");
    assert!(
        LayerHandle::reload_all(&[assembly_handle.clone()], true)
            .expect("reload assembly layer via reload_all"),
        "expected reload_all to report true"
    );
    assert_eq!(assembly_handle.identifier(), initial_assembly_id);
    assert_eq!(
        assembly_handle.resolved_path(),
        Some(initial_assembly_resolved.as_str())
    );
    assert!(!assembly_handle.is_anonymous());
    assert!(
        collect_prim_paths(&stage).contains("/World/ReloadedAssemblyChild"),
        "stage must expose child added in externally edited assembly layer"
    );
    assembly_handle
        .save()
        .expect("save reloaded assembly layer");
    assert_utf8_usda_bytes(&fixture.assembly_path, "ReloadedAssemblyChild");
}

#[test]
fn late_loaded_visual_lod_variant_layer_uses_binary_backing_and_updates_admission() {
    let dir = tempfile::tempdir().expect("create LOD fixture temp dir");
    let root_path = dir.path().join("root.usda");
    let high_path = dir.path().join("high.usda");
    let low_path = dir.path().join("low.usda");

    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Xform "Asset" (
        variants = {
            string lod = "high"
        }
        prepend variantSets = "lod"
    )
    {
        variantSet "lod" = {
            "high" (
                prepend payload = @./high.usda@
            ) {
            }
            "low" (
                prepend payload = @./low.usda@
            ) {
            }
        }
    }
}
"#;
    let high_bytes = br#"#usda 1.0
(
    defaultPrim = "Asset"
)

def Xform "Asset"
{
    def Mesh "Geom"
    {
        float3[] extent = [(0, 0, 0), (1, 1, 1)]
        int[] faceVertexCounts = [3, 3]
        int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 1), (0, 1, 1)]
    }
}
"#;
    let low_bytes = br#"#usda 1.0
(
    defaultPrim = "Asset"
)

def Xform "Asset"
{
    def Mesh "Geom"
    {
        float3[] extent = [(0, 0, 0), (1, 1, 1)]
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0, 1, 2, 3]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 1), (0, 1, 1)]
    }
}
"#;

    fs::write(&root_path, root_bytes).expect("write root.usda");
    fs::write(&high_path, high_bytes).expect("write high.usda");
    fs::write(&low_path, low_bytes).expect("write low.usda");

    let mut backing = QualifiedBinaryBacking::new();
    backing
        .encode_and_qualify_usda_layer_bounded(
            &root_path,
            root_bytes,
            DEFAULT_MAX_BINARY_LAYER_BYTES,
        )
        .expect("qualify root.usda");
    backing
        .encode_and_qualify_usda_layer_bounded(
            &high_path,
            high_bytes,
            DEFAULT_MAX_BINARY_LAYER_BYTES,
        )
        .expect("qualify high.usda");
    backing
        .encode_and_qualify_usda_layer_bounded(&low_path, low_bytes, DEFAULT_MAX_BINARY_LAYER_BYTES)
        .expect("qualify low.usda");

    let root_key = normalized_path_key(&root_path);
    let high_key = normalized_path_key(&high_path);
    let low_key = normalized_path_key(&low_path);

    let live = open_backed_live_stage(&root_path, None, backing);
    let initial = live
        .binary_backing_admission()
        .expect("initial admission report present");
    assert!(initial.canonical.admitted.contains(&root_key));
    assert!(initial.canonical.admitted.contains(&high_key));
    assert!(!initial.canonical.admitted.contains(&low_key));
    assert!(initial.visual.admitted.contains(&root_key));
    assert!(initial.visual.admitted.contains(&high_key));
    assert!(!initial.visual.admitted.contains(&low_key));

    let switched = live
        .select_visual_authored_lod("/World/Asset", "lod", Some("low"))
        .expect("switch visual authored LOD to low");
    assert!(switched, "switching from high to low LOD must report true");

    let after = live
        .binary_backing_admission()
        .expect("live admission report present after LOD switch");
    assert!(
        after.visual.admitted.contains(&low_key),
        "late-loaded visual LOD layer low.usda must hit binary cache and appear in live admission"
    );
    assert!(
        after.visual.fallback_reasons.is_empty(),
        "unexpected visual fallback reasons after LOD switch: {:?}",
        after.visual.fallback_reasons
    );
    assert!(
        !after.canonical.admitted.contains(&low_key),
        "visual-only LOD switch must not compose low.usda on the canonical stage"
    );
}

/// Custom resolver that returns valid USDA text from `open_layer_cache` to
/// verify the layer registry rejects non-USDC cache buffers and falls back to
/// canonical source composition.
struct SpoofedUsdaCacheResolver {
    inner: DefaultResolver,
    target_path: PathBuf,
    spoofed_usda: SharedBuffer,
    cache_calls: Arc<AtomicUsize>,
}

impl Resolver for SpoofedUsdaCacheResolver {
    fn create_identifier(&self, asset_path: &str, anchor: Option<&ResolvedPath>) -> String {
        self.inner.create_identifier(asset_path, anchor)
    }

    fn resolve(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.inner.resolve(asset_path)
    }

    fn resolve_for_new_asset(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.inner.resolve_for_new_asset(asset_path)
    }

    fn open_asset(&self, resolved_path: &ResolvedPath) -> io::Result<Box<dyn Asset>> {
        self.inner.open_asset(resolved_path)
    }

    fn uri_schemes(&self) -> &[&str] {
        self.inner.uri_schemes()
    }

    fn is_context_dependent_path(&self, asset_path: &str) -> bool {
        self.inner.is_context_dependent_path(asset_path)
    }

    fn in_memory_identifier<'a>(&self, asset_path: &'a str) -> Cow<'a, str> {
        self.inner.in_memory_identifier(asset_path)
    }

    fn modification_timestamp(
        &self,
        asset_path: &str,
        resolved_path: &ResolvedPath,
    ) -> Option<SystemTime> {
        self.inner.modification_timestamp(asset_path, resolved_path)
    }

    fn identity(&self) -> String {
        "test:spoofed-usda-cache-buffer".to_owned()
    }

    fn open_layer_cache(&self, resolved_path: &ResolvedPath) -> Option<AssetBuffer> {
        if normalized_path_key(resolved_path.as_ref()) == self.target_path {
            self.cache_calls.fetch_add(1, Ordering::Relaxed);
            return Some(AssetBuffer::Shared(self.spoofed_usda.clone()));
        }
        None
    }

    fn cache_id(&self) -> Option<u64> {
        self.inner.cache_id()
    }
}

#[test]
fn open_layer_cache_rejects_non_usdc_usda_text_and_falls_back_to_canonical_source() {
    let dir = tempfile::tempdir().expect("create seam guard temp dir");
    let root_path = dir.path().join("root.usda");
    let canonical_usda = br#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    custom string bim:tag = "canonical-disk-tag"
}
"#;
    let spoofed_usda = br#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    custom string bim:tag = "spoofed-usda-cache-tag"
}
"#;
    fs::write(&root_path, canonical_usda).expect("write canonical root.usda");

    let cache_calls = Arc::new(AtomicUsize::new(0));
    let resolver = SpoofedUsdaCacheResolver {
        inner: DefaultResolver::new(),
        target_path: normalized_path_key(&root_path),
        spoofed_usda: SharedBuffer::new(spoofed_usda.to_vec()),
        cache_calls: Arc::clone(&cache_calls),
    };
    let root_str = root_path.to_str().expect("UTF-8 root path");
    let stage = Stage::builder()
        .resolver(resolver)
        .load(InitialLoadSet::LoadAll)
        .open(root_str)
        .expect("open stage with non-usdc cache fallback");

    assert!(
        cache_calls.load(Ordering::Relaxed) >= 1,
        "resolver open_layer_cache must be queried for canonical .usda layer"
    );
    let tag = stage
        .prim("/World")
        .expect("lookup /World")
        .attribute("bim:tag")
        .get::<String>()
        .expect("read bim:tag");
    assert_eq!(
        tag.as_deref(),
        Some("canonical-disk-tag"),
        "LayerRegistry::read must reject non-usdc USDA text from open_layer_cache and compose canonical disk source"
    );
}
