use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Context, Result};
use openusd::ar::SharedBuffer;
use tempfile::{TempDir, tempdir};
use usd_bevy::LiveStage;
use usd_bevy::live::{
    BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource,
    QualifiedBinaryBacking, SourceFingerprint, layer_mirror_key,
};
use usd_git::{GitRepository, Repository};
use usd_model::{BlobId, HashDigest};
use usd_project::{
    ProjectId, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, StorageKey,
};
use uuid::Uuid;
use viewport_protocol::RuntimeProfile;

use super::gc::collect_layer_mirror_gc_plan;
use super::lookup::LayerMirrorLookupResult;
use super::policy::fixtures::eligible_all_layers_qualification;
use super::{
    DEFAULT_LAYER_MIRROR_BUDGET, LAYER_MIRROR_RECORD_SCHEMA_VERSION, LayerMirrorBudget,
    LayerMirrorRecord, LayerMirrorStore, LookupPhaseObserver, MAX_LAYER_MIRROR_ARTIFACT_BYTES,
    WarmLayerObserver,
};
use crate::cache::blobs::{BlobStore, FilesystemBlobStore};
use crate::cache::contract::{SceneCacheDescriptorV3, SceneCacheState};
use crate::cache::fingerprint_project;
use crate::cache::gc::{GcPolicy, collect_garbage};
use crate::cache::hydration::default_project_cache_config_hash;
use crate::cache::identity::{CacheRevisionIdentity, compute_scene_revision_identity};
use crate::cache::retention::CachePinGuard;
use crate::cache::scene::store::SceneCacheStore;
use crate::cache::sync::{
    clear_cache_invalidation_barrier, set_cache_invalidation_barrier, with_cache_lock,
};
use crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation_with_delta;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::scene::authoring::author_scene_atomic;
use crate::project::storage::{ProjectStorageLayout, install_managed_ignore};

struct ThreeLayerSceneFixture {
    _tempdir: TempDir,
    root: PathBuf,
    scene_id: SceneId,
    scene_path: PathBuf,
    assembly_path: PathBuf,
    detail_path: PathBuf,
}

impl ThreeLayerSceneFixture {
    fn create(name: &str, detail_offset: f32, detail_tag: &str) -> Result<Self> {
        let tempdir = tempdir()?;
        let root = tempdir.path().join("project");
        fs::create_dir_all(&root)?;
        Repository::init(&root)?;
        install_managed_ignore(&root)?;

        let scene_id = SceneId::new_v4();
        let manifest = ProjectManifestV1::new(
            ProjectId::new_v4(),
            name,
            ProjectRoot::Scene(scene_id),
            vec![SceneManifestEntry {
                id: scene_id,
                storage_key: StorageKey::new("root-scene")?,
                display_name: "Root Scene".to_owned(),
            }],
            Vec::new(),
        );
        ManifestStore::write_manifest_atomic(&root, &manifest)?;

        let scene_path = author_scene_atomic(&root, scene_id)?;
        let scene_dir = scene_path
            .parent()
            .context("scene file must have a parent directory")?;
        let assembly_path = scene_dir.join("assembly.usda");
        let detail_path = scene_dir.join("detail.usda");

        let fixture = Self {
            _tempdir: tempdir,
            root,
            scene_id,
            scene_path,
            assembly_path,
            detail_path,
        };
        fixture.write_detail_layer(detail_offset, detail_tag)?;
        write_file_atomic(
            &fixture.assembly_path,
            br#"#usda 1.0
(
    defaultPrim = "Assembly"
)

def Xform "Assembly" (
    payload = @./detail.usda@
)
{
}
"#,
        )?;
        fixture.write_root_layer(None)?;
        Ok(fixture)
    }

    fn write_root_layer(&self, extra_asset_attr: Option<&str>) -> Result<()> {
        let extra = extra_asset_attr
            .map(|rel| format!("    asset userProperties:extra = @{rel}@\n"))
            .unwrap_or_default();
        let content = format!(
            "#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n    metersPerUnit = 1\n    upAxis = \"Y\"\n)\n\ndef Xform \"SceneRoot\" (\n    customData = {{\n        int \"usdhub:schemaVersion\" = 2\n        string \"usdhub:sceneId\" = \"{scene_id}\"\n    }}\n)\n{{\n{extra}    def Xform \"AssemblyRef\" (\n        references = @./assembly.usda@\n    )\n    {{\n    }}\n}}\n",
            scene_id = self.scene_id,
        );
        write_file_atomic(&self.scene_path, content.as_bytes())
    }

    fn write_detail_layer(&self, offset: f32, tag: &str) -> Result<()> {
        let content = format!(
            "#usda 1.0\n(\n    defaultPrim = \"DetailGroup\"\n)\n\ndef Xform \"DetailGroup\"\n{{\n    def Mesh \"DetailMesh\"\n    {{\n        int[] faceVertexCounts = [3]\n        int[] faceVertexIndices = [0, 1, 2]\n        point3f[] points = [({offset}, 0, 0), ({x1}, 0, 0), ({offset}, 1, 0)]\n        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1)]\n        uniform token subdivisionScheme = \"none\"\n        string userProperties:tag = \"{tag}\"\n    }}\n}}\n",
            x1 = offset + 1.0,
        );
        write_file_atomic(&self.detail_path, content.as_bytes())
    }

    fn layout(&self) -> ProjectStorageLayout {
        ProjectStorageLayout::new(&self.root)
    }

    fn mirror_store(&self) -> LayerMirrorStore {
        LayerMirrorStore::with_qualification(&self.root, eligible_all_layers_qualification())
    }

    fn cache_store(&self) -> SceneCacheStore {
        SceneCacheStore::new(&self.root)
    }

    fn canonical_layer_paths(&self) -> Result<[PathBuf; 3]> {
        Ok([
            fs::canonicalize(&self.scene_path)?,
            fs::canonicalize(&self.assembly_path)?,
            fs::canonicalize(&self.detail_path)?,
        ])
    }
}

struct PauseOnceAfterFirstReserveObserver {
    paused: AtomicBool,
    reserved_tx: mpsc::Sender<String>,
    release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl WarmLayerObserver for PauseOnceAfterFirstReserveObserver {
    fn after_layer_reserved(&self, _project_root: &Path, relative_path: &str) {
        if !self.paused.swap(true, Ordering::SeqCst) {
            self.reserved_tx
                .send(relative_path.to_owned())
                .expect("notify first reserved layer");
            self.release_rx
                .lock()
                .expect("warm observer release lock is not poisoned")
                .recv()
                .expect("warm observer barrier released");
        }
    }
}

struct PauseOnLayerAfterStepAObserver {
    target_relative: String,
    paused: AtomicBool,
    paused_tx: mpsc::Sender<String>,
    release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl WarmLayerObserver for PauseOnLayerAfterStepAObserver {
    fn after_step_a(&self, _project_root: &Path, relative_path: &str) {
        if relative_path == self.target_relative && !self.paused.swap(true, Ordering::SeqCst) {
            self.paused_tx
                .send(relative_path.to_owned())
                .expect("notify paused after step A");
            self.release_rx
                .lock()
                .expect("step A observer release lock is not poisoned")
                .recv()
                .expect("step A observer barrier released");
        }
    }
}

struct CommitBarrierAfterPhaseOneObserver {
    triggered: AtomicBool,
}

impl LookupPhaseObserver for CommitBarrierAfterPhaseOneObserver {
    fn after_phase_one(&self, project_root: &Path) {
        self.triggered.store(true, Ordering::SeqCst);
        set_cache_invalidation_barrier(project_root)
            .expect("commit invalidation barrier between lookup phases");
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("layer"),
        Uuid::new_v4()
    ));
    fs::write(&temp, bytes)?;
    fs::rename(&temp, path)?;
    Ok(())
}

fn read_fixture_mirror_records(
    fixture: &ThreeLayerSceneFixture,
) -> Result<BTreeMap<String, LayerMirrorRecord>> {
    let store = fixture.mirror_store();
    let mut records = BTreeMap::new();
    for path in [
        &fixture.scene_path,
        &fixture.assembly_path,
        &fixture.detail_path,
    ] {
        let relative = path
            .strip_prefix(&fixture.root)?
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = fs::read(path)?;
        let mirror_key = HashDigest::new(layer_mirror_key(
            *blake3::hash(&bytes).as_bytes(),
            BINARY_BACKING_RECIPE_ID,
            LAYER_MIRROR_CONTEXT_ID,
        ));
        let record_path = store.mirror_record_path(mirror_key);
        let record: LayerMirrorRecord = serde_json::from_slice(
            &fs::read(&record_path).with_context(|| format!("read {}", record_path.display()))?,
        )?;
        record.validate()?;
        records.insert(relative, record);
    }
    Ok(records)
}

fn open_project_with_binary_backing(
    scene_path: &Path,
    project_root: &Path,
    backing: QualifiedBinaryBacking,
) -> Result<LiveStage> {
    let prepared = PreparedDocumentSource::capture(scene_path)?;
    LiveStage::open_prepared_document_with_binary_backing(
        scene_path,
        prepared,
        Some(project_root),
        backing,
    )
}

fn warm_scene_ready(
    fixture: &ThreeLayerSceneFixture,
) -> Result<(
    SceneCacheDescriptorV3,
    CacheRevisionIdentity,
    BTreeMap<String, LayerMirrorRecord>,
)> {
    let config_hash = default_project_cache_config_hash();
    let store = fixture.cache_store();
    let _generation = store.advance_generation(fixture.scene_id, config_hash)?;
    let mut descriptor = store
        .load_descriptor(fixture.scene_id)?
        .context("pending descriptor missing after advance_generation")?;
    descriptor.state = SceneCacheState::Ready;
    build_and_publish_managed_scene_cache_generation_with_delta(
        &fixture.root,
        &descriptor,
        None,
        &eligible_all_layers_qualification(),
    )?
    .context("managed scene cache build returned None")?;

    let published = store
        .load_descriptor(fixture.scene_id)?
        .context("published descriptor missing after build")?;
    let identity = compute_scene_revision_identity(
        &fixture.root,
        fixture.scene_id,
        RuntimeProfile::NativeMedium,
        config_hash,
    )?;
    let mirrors = read_fixture_mirror_records(fixture)?;
    Ok((published, identity, mirrors))
}

fn capture_source_inputs(
    fixture: &ThreeLayerSceneFixture,
) -> Result<(HashMap<PathBuf, SharedBuffer>, SourceFingerprint)> {
    let live = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let source_files: HashMap<PathBuf, SharedBuffer> = live
        .opened_source_files()
        .context("sealed stage missing opened source files")?
        .into_iter()
        .collect();
    let proof = live.opened_source_proof()?.fingerprint();
    Ok((source_files, proof))
}

fn lookup_mirrors(fixture: &ThreeLayerSceneFixture) -> Result<LayerMirrorLookupResult> {
    let (source_files, proof) = capture_source_inputs(fixture)?;
    fixture
        .mirror_store()
        .lookup_binary_backing_for_source(&source_files, &proof)
}

fn read_detail_tag(live: &LiveStage) -> Result<String> {
    read_stage_detail_tag(&live.stage)
}

fn read_stage_detail_tag(stage: &openusd::usd::Stage) -> Result<String> {
    stage
        .prim("/SceneRoot/AssemblyRef/DetailMesh")?
        .attribute("userProperties:tag")
        .get::<String>()?
        .context("missing userProperties:tag on /SceneRoot/AssemblyRef/DetailMesh")
}

fn shared_blob_path(layout: &ProjectStorageLayout, blob_id: &BlobId) -> PathBuf {
    layout
        .shared_cache_objects_dir()
        .join(&blob_id.0[..2])
        .join(format!("{}.blob", blob_id.0))
}

fn mirror_relative_path(fixture: &ThreeLayerSceneFixture, layer: &str) -> String {
    let rel_scene = fixture
        .scene_path
        .parent()
        .expect("scene directory")
        .strip_prefix(&fixture.root)
        .expect("scene directory inside project root");
    rel_scene.join(layer).to_string_lossy().replace('\\', "/")
}

fn scene_relative_path(fixture: &ThreeLayerSceneFixture) -> String {
    fixture
        .scene_path
        .strip_prefix(&fixture.root)
        .expect("scene file inside project root")
        .to_string_lossy()
        .replace('\\', "/")
}

fn find_fallback_reason<'a>(
    report: &'a super::lookup::LayerMirrorLookupReport,
    canonical_layer: &Path,
) -> Option<&'a str> {
    report
        .fallback_reasons
        .iter()
        .find(|(path, _)| path.as_path() == canonical_layer)
        .map(|(_, reason)| reason.as_str())
}

fn registry_contains_layer(admitted: &BTreeSet<PathBuf>, canonical_layer: &Path) -> bool {
    admitted.iter().any(|path| {
        fs::canonicalize(path)
            .ok()
            .as_deref()
            .is_some_and(|p| p == canonical_layer)
            || path.as_path() == canonical_layer
    })
}

fn run_git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("execute git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn configure_git_repo(root: &Path) {
    run_git(root, &["config", "core.autocrlf", "false"]);
    run_git(root, &["config", "user.name", "Layer Mirror Test"]);
    run_git(
        root,
        &["config", "user.email", "layer-mirror@example.invalid"],
    );
}

fn snapshot_canonical_files(fixture: &ThreeLayerSceneFixture) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut snapshot = BTreeMap::new();
    for path in [
        &fixture.scene_path,
        &fixture.assembly_path,
        &fixture.detail_path,
    ] {
        let key = path
            .strip_prefix(&fixture.root)?
            .to_string_lossy()
            .replace('\\', "/");
        snapshot.insert(key, fs::read(path)?);
    }
    let project_json = fixture.root.join("project.json");
    snapshot.insert("project.json".to_owned(), fs::read(project_json)?);
    Ok(snapshot)
}

#[test]
fn three_layer_scene_partial_edit_reuses_unchanged_mirrors_and_requalifies_descriptor() -> Result<()>
{
    let fixture = ThreeLayerSceneFixture::create("Three Layer Partial Edit", 0.0, "rev1")?;
    let (rev1_desc, _rev1_id, rev1_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(rev1_desc.state, SceneCacheState::Ready);
    assert_eq!(rev1_mirrors.len(), 3);

    let lookup_rev1 = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_rev1.report.matched_layers.len(), 3);
    assert!(lookup_rev1.report.fallback_reasons.is_empty());

    let live_rev1 =
        open_project_with_binary_backing(&fixture.scene_path, &fixture.root, lookup_rev1.backing)?;
    let admission_rev1 = live_rev1
        .binary_backing_admission()
        .context("binary backing admission missing for rev1")?;
    assert_eq!(admission_rev1.canonical.admitted.len(), 3);
    assert_eq!(admission_rev1.visual.admitted.len(), 3);
    assert_eq!(read_detail_tag(&live_rev1)?, "rev1");
    drop(live_rev1);

    // Edit only detail.usda and advance generation before measuring reuse.
    fixture.write_detail_layer(5.0, "rev2")?;
    let config_hash = default_project_cache_config_hash();
    let _rev2_generation = fixture
        .cache_store()
        .advance_generation(fixture.scene_id, config_hash)?;

    let live_for_warm = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let prepared_rev2 = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_for_warm)?;
    assert_eq!(prepared_rev2.stats.eligible_layers, 3);
    assert_eq!(prepared_rev2.stats.reused_layers, 2);
    assert_eq!(prepared_rev2.stats.generated_layers, 1);
    drop(live_for_warm);

    let mut rev2_pending = fixture
        .cache_store()
        .load_descriptor(fixture.scene_id)?
        .context("missing rev2 pending descriptor")?;
    rev2_pending.state = SceneCacheState::Ready;
    build_and_publish_managed_scene_cache_generation_with_delta(
        &fixture.root,
        &rev2_pending,
        None,
        &eligible_all_layers_qualification(),
    )?
    .context("rev2 managed cache build returned None")?;

    let rev2_desc = fixture
        .cache_store()
        .load_descriptor(fixture.scene_id)?
        .context("missing rev2 published descriptor")?;
    assert_eq!(rev2_desc.state, SceneCacheState::Ready);
    assert_ne!(rev2_desc.generation, rev1_desc.generation);
    assert_ne!(rev2_desc.revision_identity, rev1_desc.revision_identity);

    let rev2_mirrors = read_fixture_mirror_records(&fixture)?;
    assert_eq!(rev2_mirrors.len(), 3);

    let root_rel = scene_relative_path(&fixture);
    let assembly_rel = mirror_relative_path(&fixture, "assembly.usda");
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");

    assert_eq!(
        rev1_mirrors[&root_rel].mirror_key,
        rev2_mirrors[&root_rel].mirror_key
    );
    assert_eq!(
        rev1_mirrors[&root_rel].blob_id,
        rev2_mirrors[&root_rel].blob_id
    );
    assert_eq!(
        rev1_mirrors[&assembly_rel].mirror_key,
        rev2_mirrors[&assembly_rel].mirror_key
    );
    assert_eq!(
        rev1_mirrors[&assembly_rel].blob_id,
        rev2_mirrors[&assembly_rel].blob_id
    );
    assert_ne!(
        rev1_mirrors[&detail_rel].mirror_key,
        rev2_mirrors[&detail_rel].mirror_key
    );
    assert_ne!(
        rev1_mirrors[&detail_rel].blob_id,
        rev2_mirrors[&detail_rel].blob_id
    );

    let lookup_rev2 = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_rev2.report.matched_layers.len(), 3);
    let live_rev2 =
        open_project_with_binary_backing(&fixture.scene_path, &fixture.root, lookup_rev2.backing)?;
    let admission_rev2 = live_rev2
        .binary_backing_admission()
        .context("binary backing admission missing for rev2")?;
    assert_eq!(admission_rev2.canonical.admitted.len(), 3);
    assert_eq!(admission_rev2.visual.admitted.len(), 3);
    assert_eq!(read_detail_tag(&live_rev2)?, "rev2");
    Ok(())
}

#[test]
fn retire_and_interrupted_temp_files_prevent_stale_ready_and_protect_leased_backing() -> Result<()>
{
    let fixture = ThreeLayerSceneFixture::create("Retire And Temp Files", 0.0, "rev1")?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let layout = fixture.layout();

    let mirror_blobs: Vec<BlobId> = mirrors
        .values()
        .map(|entry| entry.blob_id.clone())
        .collect();
    let reader_lease = CachePinGuard::acquire(&fixture.root, Vec::new(), mirror_blobs.clone())?;

    let mirror_temp = layout
        .cache_layer_mirrors_dir()
        .join(format!(".mirror.{}.tmp", Uuid::new_v4()));
    let shared_blob_temp = layout
        .shared_cache_objects_dir()
        .join(format!(".{}.12345.99999.tmp.blob", "a".repeat(64)));
    let shared_stray_file = layout.shared_cache_objects_dir().join("desktop.ini");
    fs::write(&mirror_temp, b"{interrupted")?;
    fs::write(&shared_blob_temp, b"interrupted-blob")?;
    fs::write(&shared_stray_file, b"stray")?;

    let legacy_store = FilesystemBlobStore::new(layout.scene_cache_objects_dir(fixture.scene_id))?;
    let legacy_blob = legacy_store.put(b"legacy-unleased-payload")?;

    // Lookup ignores interrupted temp files and still matches all 3 layers.
    let lookup = lookup_mirrors(&fixture)?;
    assert_eq!(lookup.report.matched_layers.len(), 3);
    drop(lookup);

    fixture.cache_store().retire_scene(fixture.scene_id)?;
    assert!(
        !layout
            .scene_cache_descriptor_path(fixture.scene_id)
            .exists(),
        "retired scene must not retain descriptor.json"
    );

    let shared_store = FilesystemBlobStore::new(layout.shared_cache_objects_dir())?;
    for blob_id in &mirror_blobs {
        assert!(
            shared_store.contains(blob_id)?,
            "retirement must leave leased shared mirror blobs intact"
        );
    }

    let gc_while_pinned = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc_while_pinned.aborted_reason.is_none());
    for blob_id in &mirror_blobs {
        assert!(
            shared_store.contains(blob_id)?,
            "GC must preserve leased mirror blobs while pins are active"
        );
    }
    assert!(
        mirror_temp.exists() && shared_blob_temp.exists(),
        "GC must not sweep temp files while pins are active"
    );

    drop(reader_lease);
    let gc_after_release = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc_after_release.aborted_reason.is_none());
    assert!(
        !mirror_temp.exists(),
        "GC must clean orphaned .mirror.*.tmp after pins release"
    );
    assert!(
        !shared_blob_temp.exists(),
        "GC must clean orphaned .<hex>.<pid>.<nonce>.tmp.blob after pins release"
    );
    assert!(
        shared_stray_file.exists(),
        "GC must leave stray non-temp files in objects/shared untouched"
    );
    for blob_id in &mirror_blobs {
        assert!(
            !shared_store.contains(blob_id)?,
            "unreferenced shared mirror blobs must be swept after retirement and lease release"
        );
    }
    assert!(
        legacy_store.contains(&legacy_blob)?,
        "legacy per-scene object pool must never be swept by GC"
    );
    Ok(())
}

#[test]
fn corrupt_missing_incompatible_recipe_and_unsupported_layer_fall_back_to_usda_and_rebuild()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Fallback And Rebuild", 0.0, "canonical-ok")?;
    let (_desc, _identity, mirrors) = warm_scene_ready(&fixture)?;
    let layout = fixture.layout();
    let [root_canon, assembly_canon, detail_canon] = fixture.canonical_layer_paths()?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_entry = mirrors[&detail_rel].clone();
    let detail_blob_path = shared_blob_path(&layout, &detail_entry.blob_id);
    let detail_record_path = fixture
        .mirror_store()
        .mirror_record_path(detail_entry.mirror_key);

    // Subcase A: corrupt CAS blob.
    let mut corrupted = fs::read(&detail_blob_path)?;
    corrupted[0] ^= 0xFF;
    fs::write(&detail_blob_path, &corrupted)?;

    let lookup_corrupt = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_corrupt.report.matched_layers.len(), 2);
    assert_eq!(
        find_fallback_reason(&lookup_corrupt.report, &detail_canon),
        Some("corrupt_or_missing_blob")
    );
    let live_corrupt = open_project_with_binary_backing(
        &fixture.scene_path,
        &fixture.root,
        lookup_corrupt.backing,
    )?;
    assert_eq!(read_detail_tag(&live_corrupt)?, "canonical-ok");
    let admission = live_corrupt
        .binary_backing_admission()
        .context("missing binary backing admission on corrupt blob fallback")?;
    assert_eq!(admission.canonical.admitted.len(), 2);
    assert!(registry_contains_layer(
        &admission.canonical.admitted,
        &root_canon
    ));
    assert!(registry_contains_layer(
        &admission.canonical.admitted,
        &assembly_canon
    ));
    assert!(!registry_contains_layer(
        &admission.canonical.admitted,
        &detail_canon
    ));
    assert_eq!(admission.visual.admitted.len(), 2);
    assert!(registry_contains_layer(
        &admission.visual.admitted,
        &root_canon
    ));
    assert!(registry_contains_layer(
        &admission.visual.admitted,
        &assembly_canon
    ));
    assert!(!registry_contains_layer(
        &admission.visual.admitted,
        &detail_canon
    ));
    drop(live_corrupt);

    // Re-warm restores the corrupted CAS blob while preserving the valid mirror record.
    let live_rewarm = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let rewarm = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_rewarm)?;
    assert_eq!(rewarm.stats.reused_layers, 3);
    assert_eq!(rewarm.stats.generated_layers, 0);
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);

    // Subcase B: missing CAS blob.
    fs::remove_file(&detail_blob_path)?;
    let lookup_missing = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_missing.report.matched_layers.len(), 2);
    assert_eq!(
        find_fallback_reason(&lookup_missing.report, &detail_canon),
        Some("corrupt_or_missing_blob")
    );

    fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_rewarm)?;
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);

    // Subcase C: corrupt mirror record JSON falls back on lookup and is swept
    // cleanly by GC without aborting collection.
    fs::write(&detail_record_path, b"{not valid json")?;
    let lookup_bad_record = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_bad_record.report.matched_layers.len(), 2);
    assert_eq!(
        find_fallback_reason(&lookup_bad_record.report, &detail_canon),
        Some("corrupt_mirror_record")
    );

    let gc_cleaned = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(
        gc_cleaned.aborted_reason.is_none(),
        "corrupt layer mirror record must not abort GC: {:?}",
        gc_cleaned.aborted_reason
    );
    assert!(
        !detail_record_path.exists(),
        "corrupt layer mirror record must be removed by GC"
    );

    fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_rewarm)?;
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);

    // Subcase D: incompatible recipe record stored at current mirror key path.
    let mut legacy_record: LayerMirrorRecord =
        serde_json::from_slice(&fs::read(&detail_record_path)?)?;
    legacy_record.recipe_id = "openusd-legacy-recipe-v0".to_owned();
    legacy_record.integrity = legacy_record.compute_integrity()?;
    fs::write(
        &detail_record_path,
        serde_json::to_vec_pretty(&legacy_record)?,
    )?;
    let lookup_incompatible = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_incompatible.report.matched_layers.len(), 2);
    let incompatible_reason = find_fallback_reason(&lookup_incompatible.report, &detail_canon)
        .context("missing fallback reason for incompatible recipe record")?;
    assert!(
        matches!(
            incompatible_reason,
            "incompatible_recipe" | "corrupt_mirror_record"
        ),
        "unexpected fallback reason: {incompatible_reason}"
    );

    fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_rewarm)?;
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);

    // Subcase E: cache invalidation barrier suppresses mirror lookup until cleared.
    set_cache_invalidation_barrier(&fixture.root)?;
    let lookup_barrier = lookup_mirrors(&fixture)?;
    assert!(lookup_barrier.report.invalidation_barrier_active);
    assert!(lookup_barrier.backing.is_empty());

    clear_cache_invalidation_barrier(&fixture.root)?;
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);
    drop(live_rewarm);

    // Subcase F: valid canonical .usda layer using a construct unsupported by
    // USDC crate encoding (splines) is skipped cleanly without failing valid
    // siblings, and falls back to canonical .usda on read.
    let unsupported_path = fixture
        .scene_path
        .parent()
        .context("scene directory")?
        .join("unsupported_spline.usda");
    write_file_atomic(
        &unsupported_path,
        br#"#usda 1.0
(
    defaultPrim = "SplineNote"
)

def Xform "SplineNote"
{
    float s.spline = {
        1: 2,
    }
}
"#,
    )?;
    fixture.write_root_layer(Some("./unsupported_spline.usda"))?;
    let live_with_unsupported =
        LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let unsupported_warm = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_with_unsupported)?;
    assert_eq!(
        unsupported_warm.stats.eligible_layers, 4,
        "all 4 canonical .usda layers (3 valid + 1 unsupported spline) must be eligible"
    );
    assert_eq!(
        unsupported_warm.stats.skipped_layers, 1,
        "unsupported .usda spline layer must be skipped cleanly"
    );
    assert_eq!(
        unsupported_warm.stats.reused_layers + unsupported_warm.stats.generated_layers,
        3,
        "all 3 valid sibling layers must still warm cleanly"
    );
    drop(unsupported_warm);
    drop(live_with_unsupported);

    let unsupported_canon = fs::canonicalize(&unsupported_path)?;
    let lookup_unsupported = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_unsupported.report.matched_layers.len(), 3);
    assert_eq!(
        find_fallback_reason(&lookup_unsupported.report, &unsupported_canon),
        Some("mirror_missing")
    );
    let live_unsupported = open_project_with_binary_backing(
        &fixture.scene_path,
        &fixture.root,
        lookup_unsupported.backing,
    )?;
    assert_eq!(read_detail_tag(&live_unsupported)?, "canonical-ok");
    drop(live_unsupported);
    Ok(())
}

#[test]
fn branch_checkout_reuses_retained_layer_mirrors_without_stale_scene_or_anchor() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Branch Checkout Mirrors", 0.0, "branch-v1")?;
    configure_git_repo(&fixture.root);
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "commit v1"]);

    let repo = Repository::open(&fixture.root)?;
    let main_branch = repo
        .current_branch()?
        .context("expected named initial branch")?;
    assert!(
        !repo.working_tree_status()?.dirty,
        "initial committed working tree must be clean"
    );

    let (_v1_desc, _v1_id, v1_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(v1_mirrors.len(), 3);
    assert!(
        !Repository::open(&fixture.root)?
            .working_tree_status()?
            .dirty,
        "cache directory must remain ignored by Git after warming v1"
    );

    run_git(&fixture.root, &["checkout", "-b", "feature"]);
    fixture.write_detail_layer(8.0, "branch-v2")?;
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "commit v2"]);

    let config_hash = default_project_cache_config_hash();
    let _v2_gen = fixture
        .cache_store()
        .advance_generation(fixture.scene_id, config_hash)?;
    let live_v2 = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let v2_warm = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_v2)?;
    assert_eq!(v2_warm.stats.reused_layers, 2);
    assert_eq!(v2_warm.stats.generated_layers, 1);
    drop(live_v2);

    // Switch back to main (v1) and verify immediate reuse of retained v1 mirrors.
    run_git(&fixture.root, &["checkout", &main_branch]);
    let lookup_v1 = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_v1.report.matched_layers.len(), 3);

    let live_v1 =
        open_project_with_binary_backing(&fixture.scene_path, &fixture.root, lookup_v1.backing)?;
    assert_eq!(read_detail_tag(&live_v1)?, "branch-v1");
    let expected_root = fs::canonicalize(&fixture.scene_path)?;
    assert_eq!(
        fs::canonicalize(
            live_v1
                .opened_source_path()
                .context("missing opened source path")?
        )?,
        expected_root
    );
    assert_eq!(
        live_v1
            .stage
            .root_layer()
            .resolved_path()
            .and_then(|p| fs::canonicalize(p).ok()),
        Some(expected_root)
    );
    drop(live_v1);

    let live_v1_check = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let v1_rewarm = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_v1_check)?;
    assert_eq!(v1_rewarm.stats.reused_layers, 3);
    assert_eq!(v1_rewarm.stats.generated_layers, 0);
    assert!(
        !Repository::open(&fixture.root)?
            .working_tree_status()?
            .dirty,
        "Git working tree must stay clean across branch switches and mirror reuse"
    );
    Ok(())
}

#[test]
fn deleting_all_caches_leaves_canonical_project_and_git_unchanged_and_reconstructible() -> Result<()>
{
    let fixture = ThreeLayerSceneFixture::create("Delete All Caches", 0.0, "durable-v1")?;
    configure_git_repo(&fixture.root);
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "baseline"]);

    let (_desc, _id, _mirrors) = warm_scene_ready(&fixture)?;
    let repo_before = Repository::open(&fixture.root)?;
    let head_before = repo_before.head()?;
    let status_before = repo_before.working_tree_status()?;
    assert!(!status_before.dirty);

    let canonical_before = snapshot_canonical_files(&fixture)?;
    let fingerprint_before = fingerprint_project(&fixture.root)?;

    let cache_dir = fixture.layout().cache_dir();
    assert!(cache_dir.exists());
    fs::remove_dir_all(&cache_dir)?;
    assert!(!cache_dir.exists());

    assert_eq!(snapshot_canonical_files(&fixture)?, canonical_before);
    assert_eq!(fingerprint_project(&fixture.root)?, fingerprint_before);
    let repo_after = Repository::open(&fixture.root)?;
    assert_eq!(repo_after.head()?, head_before);
    assert!(!repo_after.working_tree_status()?.dirty);

    // Lookup cleanly misses and canonical .usda opening still works.
    let lookup_empty = lookup_mirrors(&fixture)?;
    assert!(lookup_empty.backing.is_empty());
    let live_fallback =
        open_project_with_binary_backing(&fixture.scene_path, &fixture.root, lookup_empty.backing)?;
    assert_eq!(read_detail_tag(&live_fallback)?, "durable-v1");
    drop(live_fallback);

    // Re-warming reconstructs all 3 mirrors and Ready descriptor cleanly.
    let (rebuilt_desc, _rebuilt_id, rebuilt_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(rebuilt_desc.state, SceneCacheState::Ready);
    assert_eq!(rebuilt_mirrors.len(), 3);
    let lookup_rebuilt = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_rebuilt.report.matched_layers.len(), 3);
    Ok(())
}

#[test]
fn misassociated_valid_crate_record_is_rejected_on_lookup_and_warm_reuse() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Misassociated Mirror", 0.0, "canonical-a")?;
    let (_desc, _identity, mirrors) = warm_scene_ready(&fixture)?;
    let [root_canon, assembly_canon, detail_canon] = fixture.canonical_layer_paths()?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_entry = mirrors[&detail_rel].clone();
    let detail_record_path = fixture
        .mirror_store()
        .mirror_record_path(detail_entry.mirror_key);

    // Encode a valid USDC payload from different canonical USDA content.
    let other_detail_bytes = br#"#usda 1.0
(
    defaultPrim = "DetailGroup"
)

def Xform "DetailGroup"
{
    def Mesh "DetailMesh"
    {
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(42, 0, 0), (43, 0, 0), (42, 1, 0)]
        string userProperties:tag = "wrong-b"
    }
}
"#;
    let other_backing = QualifiedBinaryBacking::from_canonical_usda_layer_bounded(
        &fixture.detail_path,
        other_detail_bytes,
        MAX_LAYER_MIRROR_ARTIFACT_BYTES,
    )?;
    let other_layer = other_backing
        .layer(&fixture.detail_path)
        .context("encoded substitute layer missing")?;
    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let blob_id_b = shared_store.put(other_layer.usdc_bytes())?;
    assert_eq!(
        blob_id_b.0,
        HashDigest::new(other_layer.artifact_blake3()).to_hex()
    );

    // Overwrite detail.usda's mirror record with self-consistent metadata that
    // points canonical digest A to valid crate blob B.
    let mut forged_record: LayerMirrorRecord =
        serde_json::from_slice(&fs::read(&detail_record_path)?)?;
    assert_ne!(forged_record.blob_id, blob_id_b);
    forged_record.blob_id = blob_id_b.clone();
    forged_record.byte_size = other_layer.byte_len() as u64;
    forged_record.integrity = forged_record.compute_integrity()?;
    forged_record.validate()?;
    fs::write(
        &detail_record_path,
        serde_json::to_vec_pretty(&forged_record)?,
    )?;
    drop(other_backing);

    let lookup = lookup_mirrors(&fixture)?;
    assert_eq!(lookup.report.matched_layers.len(), 2);
    assert_eq!(
        find_fallback_reason(&lookup.report, &detail_canon),
        Some("authored_equivalence_not_proven")
    );
    let live =
        open_project_with_binary_backing(&fixture.scene_path, &fixture.root, lookup.backing)?;
    assert_eq!(read_detail_tag(&live)?, "canonical-a");
    let admission = live
        .binary_backing_admission()
        .context("missing binary backing admission on misassociated mirror fallback")?;
    assert_eq!(admission.canonical.admitted.len(), 2);
    assert!(registry_contains_layer(
        &admission.canonical.admitted,
        &root_canon
    ));
    assert!(registry_contains_layer(
        &admission.canonical.admitted,
        &assembly_canon
    ));
    drop(live);

    // Warm reuse must reject the non-equivalent mirror, re-encode canonical A,
    // and replace the forged record.
    let live_rewarm = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let prepared = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_rewarm)?;
    assert_eq!(prepared.stats.reused_layers, 2);
    assert_eq!(prepared.stats.generated_layers, 1);
    drop(prepared);

    let repaired_record: LayerMirrorRecord =
        serde_json::from_slice(&fs::read(&detail_record_path)?)?;
    repaired_record.validate()?;
    assert_ne!(repaired_record.blob_id, blob_id_b);
    assert_eq!(repaired_record.blob_id, detail_entry.blob_id);

    let lookup_after = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_after.report.matched_layers.len(), 3);
    assert!(lookup_after.report.fallback_reasons.is_empty());
    let live_after =
        open_project_with_binary_backing(&fixture.scene_path, &fixture.root, lookup_after.backing)?;
    assert_eq!(read_detail_tag(&live_after)?, "canonical-a");
    Ok(())
}

#[test]
fn worker_per_layer_reservation_protects_new_and_reused_blobs_from_concurrent_zero_extra_gc()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Per Layer Reservation", 0.0, "rev1")?;
    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;

    // Pass 1: newly generated blob must survive GC while worker pauses after layer 1.
    let (reserved_tx_gen, reserved_rx_gen) = mpsc::channel();
    let (release_tx_gen, release_rx_gen) = mpsc::channel();
    let observer_gen = PauseOnceAfterFirstReserveObserver {
        paused: AtomicBool::new(false),
        reserved_tx: reserved_tx_gen,
        release_rx: Arc::new(Mutex::new(release_rx_gen)),
    };
    let worker_root = fixture.root.clone();
    let worker_scene_path = fixture.scene_path.clone();
    let worker_gen = std::thread::spawn(move || -> Result<_> {
        let live = LiveStage::open_project_document(&worker_scene_path, &worker_root)?;
        LayerMirrorStore::with_qualification(&worker_root, eligible_all_layers_qualification())
            .warm_mirrors_for_sealed_stage_with_budget_and_observer(
                &live,
                DEFAULT_LAYER_MIRROR_BUDGET,
                &observer_gen,
            )
    });

    let first_gen_rel = reserved_rx_gen
        .recv()
        .expect("worker paused after reserving first generated layer");
    let first_gen_bytes = fs::read(fixture.root.join(&first_gen_rel))?;
    let first_gen_key = HashDigest::new(layer_mirror_key(
        *blake3::hash(&first_gen_bytes).as_bytes(),
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ));
    let first_gen_record: LayerMirrorRecord = serde_json::from_slice(&fs::read(
        fixture.mirror_store().mirror_record_path(first_gen_key),
    )?)?;
    first_gen_record.validate()?;
    let first_gen_blob = first_gen_record.blob_id;
    assert!(shared_store.contains(&first_gen_blob)?);

    let gc_during_gen = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc_during_gen.aborted_reason.is_none());
    assert!(
        shared_store.contains(&first_gen_blob)?,
        "reserved newly generated mirror blob must survive concurrent GC"
    );

    release_tx_gen
        .send(())
        .expect("release paused generation worker");
    let prepared_gen = worker_gen
        .join()
        .expect("generation worker did not panic")?;
    assert_eq!(prepared_gen.stats.generated_layers, 3);
    assert_eq!(prepared_gen.stats.reused_layers, 0);
    assert_eq!(prepared_gen.pin_ids().len(), 3);
    // Drop leases without running GC so Pass 2 starts with unreferenced on-disk mirrors.
    drop(prepared_gen);

    // Pass 2: reused blob must survive GC while worker pauses after layer 1.
    let (reserved_tx_reuse, reserved_rx_reuse) = mpsc::channel();
    let (release_tx_reuse, release_rx_reuse) = mpsc::channel();
    let observer_reuse = PauseOnceAfterFirstReserveObserver {
        paused: AtomicBool::new(false),
        reserved_tx: reserved_tx_reuse,
        release_rx: Arc::new(Mutex::new(release_rx_reuse)),
    };
    let worker_root = fixture.root.clone();
    let worker_scene_path = fixture.scene_path.clone();
    let worker_reuse = std::thread::spawn(move || -> Result<_> {
        let live = LiveStage::open_project_document(&worker_scene_path, &worker_root)?;
        LayerMirrorStore::with_qualification(&worker_root, eligible_all_layers_qualification())
            .warm_mirrors_for_sealed_stage_with_budget_and_observer(
                &live,
                DEFAULT_LAYER_MIRROR_BUDGET,
                &observer_reuse,
            )
    });

    let first_reuse_rel = reserved_rx_reuse
        .recv()
        .expect("worker paused after reserving first reused layer");
    assert_eq!(first_reuse_rel, first_gen_rel);
    assert!(shared_store.contains(&first_gen_blob)?);

    let gc_during_reuse = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc_during_reuse.aborted_reason.is_none());
    assert!(
        shared_store.contains(&first_gen_blob)?,
        "reserved reused mirror blob must survive concurrent GC"
    );

    release_tx_reuse
        .send(())
        .expect("release paused reuse worker");
    let prepared_reuse = worker_reuse.join().expect("reuse worker did not panic")?;
    assert_eq!(prepared_reuse.stats.reused_layers, 1);
    assert_eq!(prepared_reuse.stats.generated_layers, 2);
    assert_eq!(prepared_reuse.pin_ids().len(), 3);
    Ok(())
}

#[test]
fn lookup_enforces_deterministic_source_layer_count_and_total_byte_budgets() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Budget Bounds", 0.0, "budget-v1")?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let [root_canon, assembly_canon, detail_canon] = fixture.canonical_layer_paths()?;
    let assembly_rel = mirror_relative_path(&fixture, "assembly.usda");
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let root_rel = scene_relative_path(&fixture);
    assert!(assembly_rel < detail_rel && detail_rel < root_rel);

    let (source_files, proof) = capture_source_inputs(&fixture)?;
    let noop = super::NoopLookupObserver;

    // Layer-count cap must pick the same sorted prefix regardless of HashMap insertion order.
    let mut forward_sources = HashMap::new();
    for path in [&root_canon, &assembly_canon, &detail_canon] {
        forward_sources.insert(path.clone(), source_files[path].clone());
    }
    let mut reverse_sources = HashMap::with_capacity(16);
    for path in [&detail_canon, &root_canon, &assembly_canon] {
        reverse_sources.insert(path.clone(), source_files[path].clone());
    }
    let count_budget = LayerMirrorBudget {
        max_layers: 2,
        ..DEFAULT_LAYER_MIRROR_BUDGET
    };
    for candidate_sources in [&forward_sources, &reverse_sources] {
        let lookup = fixture
            .mirror_store()
            .lookup_binary_backing_for_source_with_budget_and_observer(
                &fixture.root,
                candidate_sources,
                &proof,
                count_budget,
                &noop,
            )?;
        assert_eq!(lookup.report.matched_layers.len(), 2);
        assert!(lookup.report.matched_layers.contains(&assembly_canon));
        assert!(lookup.report.matched_layers.contains(&detail_canon));
        assert_eq!(
            find_fallback_reason(&lookup.report, &root_canon),
            Some("layer_count_budget_exceeded")
        );
    }

    // Total artifact byte cap admits the sorted prefix and skips the excess layer.
    let prefix_artifact_bytes = mirrors[&assembly_rel].byte_size + mirrors[&detail_rel].byte_size;
    let total_byte_budget = LayerMirrorBudget {
        max_total_artifact_bytes: prefix_artifact_bytes,
        ..DEFAULT_LAYER_MIRROR_BUDGET
    };
    let lookup_total = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_with_budget_and_observer(
            &fixture.root,
            &source_files,
            &proof,
            total_byte_budget,
            &noop,
        )?;
    assert_eq!(lookup_total.report.matched_layers.len(), 2);
    assert!(lookup_total.report.matched_layers.contains(&assembly_canon));
    assert!(lookup_total.report.matched_layers.contains(&detail_canon));
    assert_eq!(
        find_fallback_reason(&lookup_total.report, &root_canon),
        Some("artifact_byte_budget_exceeded")
    );

    // Source byte cap rejects oversized source layers before hashing.
    let detail_source_len = source_files[&detail_canon].as_ref().len();
    let max_source_len = source_files
        .values()
        .map(|buf| buf.as_ref().len())
        .max()
        .unwrap_or(0);
    let min_source_len = source_files
        .values()
        .map(|buf| buf.as_ref().len())
        .min()
        .unwrap_or(0);
    assert!(detail_source_len == max_source_len && min_source_len < max_source_len);

    let source_budget = LayerMirrorBudget {
        max_source_bytes: max_source_len - 1,
        ..DEFAULT_LAYER_MIRROR_BUDGET
    };
    let lookup_source = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_with_budget_and_observer(
            &fixture.root,
            &source_files,
            &proof,
            source_budget,
            &noop,
        )?;
    assert_eq!(
        find_fallback_reason(&lookup_source.report, &detail_canon),
        Some("source_budget_exceeded")
    );
    assert!(!lookup_source.report.matched_layers.contains(&detail_canon));
    assert!(!lookup_source.report.matched_layers.is_empty());
    Ok(())
}

#[test]
fn invalidation_barrier_committed_before_lock_or_between_lookup_phases_blocks_admission()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Lookup Barrier", 0.0, "barrier-v1")?;
    warm_scene_ready(&fixture)?;
    let (source_files, proof) = capture_source_inputs(&fixture)?;

    // Case 1: barrier committed while holding the Project cache lock before lookup acquires phase 1.
    let (ready_tx, ready_rx) = mpsc::channel();
    let worker_root = fixture.root.clone();
    let worker_sources = source_files.clone();
    let worker_proof = proof.clone();
    let worker_result = with_cache_lock(&fixture.root, "barrier-hold", || {
        set_cache_invalidation_barrier(&fixture.root)?;
        let handle = std::thread::spawn(move || -> Result<LayerMirrorLookupResult> {
            ready_tx.send(()).expect("lookup worker started");
            LayerMirrorStore::with_qualification(&worker_root, eligible_all_layers_qualification())
                .lookup_binary_backing_for_source(&worker_sources, &worker_proof)
        });
        ready_rx.recv().expect("wait for lookup worker launch");
        Ok(handle)
    })?;
    let blocked_before_lock = worker_result.join().expect("lookup worker did not panic")?;
    assert!(blocked_before_lock.report.invalidation_barrier_active);
    assert!(blocked_before_lock.report.matched_layers.is_empty());
    assert!(blocked_before_lock.backing.is_empty());

    clear_cache_invalidation_barrier(&fixture.root)?;

    // Case 2: barrier committed strictly between phase 1 and phase 3 blocks admission.
    let observer = CommitBarrierAfterPhaseOneObserver {
        triggered: AtomicBool::new(false),
    };
    let blocked_between_phases = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_with_budget_and_observer(
            &fixture.root,
            &source_files,
            &proof,
            DEFAULT_LAYER_MIRROR_BUDGET,
            &observer,
        )?;
    assert!(observer.triggered.load(Ordering::SeqCst));
    assert!(blocked_between_phases.report.invalidation_barrier_active);
    assert!(blocked_between_phases.report.matched_layers.is_empty());
    assert!(blocked_between_phases.backing.is_empty());

    clear_cache_invalidation_barrier(&fixture.root)?;
    let recovered = lookup_mirrors(&fixture)?;
    assert!(!recovered.report.invalidation_barrier_active);
    assert_eq!(recovered.report.matched_layers.len(), 3);
    Ok(())
}

#[test]
fn concurrent_same_key_worker_reuses_committed_winner_without_overwriting_record() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Concurrent Absent Race", 0.0, "winner-v1")?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_bytes = fs::read(&fixture.detail_path)?;
    let detail_key = HashDigest::new(layer_mirror_key(
        *blake3::hash(&detail_bytes).as_bytes(),
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ));
    let detail_record_path = fixture.mirror_store().mirror_record_path(detail_key);
    assert!(!detail_record_path.exists());

    let (paused_tx, paused_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let observer = PauseOnLayerAfterStepAObserver {
        target_relative: detail_rel.clone(),
        paused: AtomicBool::new(false),
        paused_tx,
        release_rx: Arc::new(Mutex::new(release_rx)),
    };

    let worker_root = fixture.root.clone();
    let worker_scene_path = fixture.scene_path.clone();
    let worker_a = std::thread::spawn(move || -> Result<_> {
        let live = LiveStage::open_project_document(&worker_scene_path, &worker_root)?;
        LayerMirrorStore::with_qualification(&worker_root, eligible_all_layers_qualification())
            .warm_mirrors_for_sealed_stage_with_budget_and_observer(
                &live,
                DEFAULT_LAYER_MIRROR_BUDGET,
                &observer,
            )
    });

    let paused_layer = paused_rx
        .recv()
        .expect("worker A paused on detail.usda after step A");
    assert_eq!(paused_layer, detail_rel);

    // Worker B wins the race and commits valid record + blob while Worker A is paused.
    let live_b = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let prepared_b = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_b)?;
    assert_eq!(prepared_b.stats.reused_layers, 1);
    assert_eq!(prepared_b.stats.generated_layers, 2);
    assert_eq!(prepared_b.stats.skipped_layers, 0);
    let winner_bytes = fs::read(&detail_record_path)?;
    let winner_record: LayerMirrorRecord = serde_json::from_slice(&winner_bytes)?;
    winner_record.validate()?;
    let winner_blob = winner_record.blob_id.clone();
    drop(prepared_b);
    drop(live_b);

    release_tx
        .send(())
        .expect("release worker A after worker B commit");
    let prepared_a = worker_a.join().expect("worker A did not panic")?;

    assert_eq!(
        fs::read(&detail_record_path)?,
        winner_bytes,
        "worker A must preserve worker B's committed record bytes verbatim"
    );
    assert_eq!(prepared_a.stats.generated_layers, 1);
    assert_eq!(prepared_a.stats.reused_layers, 2);
    assert_eq!(prepared_a.stats.skipped_layers, 0);
    assert_eq!(prepared_a.pin_ids().len(), 3);
    assert!(prepared_a.blob_ids.contains(&winner_blob));

    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let gc = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc.aborted_reason.is_none());
    assert!(
        shared_store.contains(&winner_blob)?,
        "winner blob must stay protected by worker A's continuous pin"
    );
    Ok(())
}

#[test]
fn concurrent_repair_worker_reuses_winner_without_overwriting_record() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Concurrent Repair Race", 0.0, "repaired-v1")?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_entry = mirrors[&detail_rel].clone();
    let detail_record_path = fixture
        .mirror_store()
        .mirror_record_path(detail_entry.mirror_key);

    // Plant corrupt record bytes so Worker A observes an invalid record version in Step A.
    let corrupt_bytes = b"{corrupt mirror record";
    fs::write(&detail_record_path, corrupt_bytes)?;

    let (paused_tx, paused_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let observer = PauseOnLayerAfterStepAObserver {
        target_relative: detail_rel.clone(),
        paused: AtomicBool::new(false),
        paused_tx,
        release_rx: Arc::new(Mutex::new(release_rx)),
    };

    let worker_root = fixture.root.clone();
    let worker_scene_path = fixture.scene_path.clone();
    let worker_a = std::thread::spawn(move || -> Result<_> {
        let live = LiveStage::open_project_document(&worker_scene_path, &worker_root)?;
        LayerMirrorStore::with_qualification(&worker_root, eligible_all_layers_qualification())
            .warm_mirrors_for_sealed_stage_with_budget_and_observer(
                &live,
                DEFAULT_LAYER_MIRROR_BUDGET,
                &observer,
            )
    });

    let paused_layer = paused_rx
        .recv()
        .expect("worker A paused on corrupt detail.usda after step A");
    assert_eq!(paused_layer, detail_rel);

    // Worker B repairs detail.usda while Worker A is paused.
    let live_b = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let prepared_b = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage(&live_b)?;
    assert_eq!(prepared_b.stats.reused_layers, 2);
    assert_eq!(prepared_b.stats.generated_layers, 1);
    assert_eq!(prepared_b.stats.skipped_layers, 0);
    let winner_bytes = fs::read(&detail_record_path)?;
    assert_ne!(winner_bytes.as_slice(), corrupt_bytes);
    let winner_record: LayerMirrorRecord = serde_json::from_slice(&winner_bytes)?;
    winner_record.validate()?;
    let winner_blob = winner_record.blob_id.clone();
    drop(prepared_b);
    drop(live_b);

    release_tx
        .send(())
        .expect("release worker A after worker B repair");
    let prepared_a = worker_a.join().expect("worker A did not panic")?;

    assert_eq!(
        fs::read(&detail_record_path)?,
        winner_bytes,
        "worker A must preserve worker B's repaired record bytes verbatim"
    );
    assert_eq!(prepared_a.stats.generated_layers, 0);
    assert_eq!(prepared_a.stats.reused_layers, 3);
    assert_eq!(prepared_a.stats.skipped_layers, 0);
    assert_eq!(prepared_a.pin_ids().len(), 3);
    assert!(prepared_a.blob_ids.contains(&winner_blob));
    Ok(())
}

#[test]
fn oversized_corrupt_cas_blob_is_rejected_bounded_without_unbounded_read_or_overwrite() -> Result<()>
{
    let fixture = ThreeLayerSceneFixture::create("Oversized Blob", 0.0, "bounded-v1")?;
    let (_desc, _identity, mirrors) = warm_scene_ready(&fixture)?;
    let [root_canon, assembly_canon, detail_canon] = fixture.canonical_layer_paths()?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_entry = mirrors[&detail_rel].clone();
    let detail_blob_path = shared_blob_path(&fixture.layout(), &detail_entry.blob_id);

    let max_valid_artifact = mirrors
        .values()
        .map(|entry| entry.byte_size as usize)
        .max()
        .unwrap_or(0);
    let small_cap = max_valid_artifact + 1024;
    let small_budget = LayerMirrorBudget {
        max_artifact_bytes: small_cap,
        ..DEFAULT_LAYER_MIRROR_BUDGET
    };

    // Overwrite detail.usda's CAS blob with a file strictly larger than the parameterized cap.
    let oversized_bytes = vec![0xA5u8; small_cap + 4096];
    fs::write(&detail_blob_path, &oversized_bytes)?;

    let (source_files, proof) = capture_source_inputs(&fixture)?;
    let lookup = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_with_budget_and_observer(
            &fixture.root,
            &source_files,
            &proof,
            small_budget,
            &super::NoopLookupObserver,
        )?;
    assert_eq!(lookup.report.matched_layers.len(), 2);
    assert!(lookup.report.matched_layers.contains(&root_canon));
    assert!(lookup.report.matched_layers.contains(&assembly_canon));
    assert_eq!(
        find_fallback_reason(&lookup.report, &detail_canon),
        Some("corrupt_or_missing_blob")
    );

    let live_rewarm = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;
    let rewarm = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage_with_budget_and_observer(
            &live_rewarm,
            small_budget,
            &super::NoopWarmObserver,
        )?;
    assert_eq!(rewarm.stats.reused_layers, 2);
    assert_eq!(rewarm.stats.generated_layers, 0);
    assert_eq!(rewarm.stats.skipped_layers, 1);
    assert_eq!(
        fs::metadata(&detail_blob_path)?.len(),
        oversized_bytes.len() as u64
    );
    assert_eq!(
        fs::read(&detail_blob_path)?,
        oversized_bytes,
        "oversized blob file must not be overwritten by bounded put"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum CasMutationKind {
    Delete,
    FlipByte,
    AppendByte,
}

fn rewrite_detail_mirror_with_old_timestamp(
    fixture: &ThreeLayerSceneFixture,
    detail_record_path: &Path,
    detail_blob_path: &Path,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut record: LayerMirrorRecord = serde_json::from_slice(&fs::read(detail_record_path)?)?;
    record.created_at_unix_secs = 1_700_000_000;
    record.integrity = record.compute_integrity()?;
    record.validate()?;
    let saved_record_bytes = serde_json::to_vec_pretty(&record)?;
    write_file_atomic(detail_record_path, &saved_record_bytes)?;
    let saved_blob_bytes = fs::read(detail_blob_path)?;
    assert!(fixture.mirror_store().mirror_record_path(record.mirror_key) == detail_record_path);
    Ok((saved_record_bytes, saved_blob_bytes))
}

#[test]
fn in_budget_length_increasing_cas_corruption_recovers_and_preserves_valid_record() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("In Budget Length Corruption", 0.0, "bounded-v2")?;
    let (_desc, _identity, mirrors) = warm_scene_ready(&fixture)?;
    let [root_canon, assembly_canon, detail_canon] = fixture.canonical_layer_paths()?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_entry = mirrors[&detail_rel].clone();
    let detail_record_path = fixture
        .mirror_store()
        .mirror_record_path(detail_entry.mirror_key);
    let detail_blob_path = shared_blob_path(&fixture.layout(), &detail_entry.blob_id);

    let (saved_record_bytes, saved_blob_bytes) =
        rewrite_detail_mirror_with_old_timestamp(&fixture, &detail_record_path, &detail_blob_path)?;

    let max_valid_artifact = mirrors
        .values()
        .map(|entry| entry.byte_size as usize)
        .max()
        .unwrap_or(0);
    let total_valid_artifacts: u64 = mirrors.values().map(|entry| entry.byte_size).sum();
    let cap = max_valid_artifact + 64;
    let bounded_budget = LayerMirrorBudget {
        max_artifact_bytes: cap,
        max_total_artifact_bytes: total_valid_artifacts + cap as u64,
        ..DEFAULT_LAYER_MIRROR_BUDGET
    };
    let (source_files, proof) = capture_source_inputs(&fixture)?;
    let live_rewarm = LiveStage::open_project_document(&fixture.scene_path, &fixture.root)?;

    // Subcase A: L + 1 <= cap recovers the blob and preserves the valid record verbatim.
    let mut plus_one_corrupt = saved_blob_bytes.clone();
    plus_one_corrupt.push(0x5A);
    assert!(plus_one_corrupt.len() <= cap);
    fs::write(&detail_blob_path, &plus_one_corrupt)?;

    let lookup_plus_one = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_with_budget_and_observer(
            &fixture.root,
            &source_files,
            &proof,
            bounded_budget,
            &super::NoopLookupObserver,
        )?;
    assert_eq!(lookup_plus_one.report.matched_layers.len(), 2);
    assert!(lookup_plus_one.report.matched_layers.contains(&root_canon));
    assert!(
        lookup_plus_one
            .report
            .matched_layers
            .contains(&assembly_canon)
    );
    assert_eq!(
        find_fallback_reason(&lookup_plus_one.report, &detail_canon),
        Some("corrupt_or_missing_blob")
    );

    let rewarm_plus_one = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage_with_budget_and_observer(
            &live_rewarm,
            bounded_budget,
            &super::NoopWarmObserver,
        )?;
    assert_eq!(rewarm_plus_one.stats.reused_layers, 3);
    assert_eq!(rewarm_plus_one.stats.generated_layers, 0);
    assert_eq!(rewarm_plus_one.stats.skipped_layers, 0);
    assert_eq!(fs::read(&detail_record_path)?, saved_record_bytes);
    assert_eq!(fs::read(&detail_blob_path)?, saved_blob_bytes);
    drop(rewarm_plus_one);
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);

    // Subcase B: exact boundary actual_len == cap recovers the blob and preserves the record.
    let mut corrupt_at_cap = saved_blob_bytes.clone();
    corrupt_at_cap.resize(cap, 0x5A);
    assert_eq!(corrupt_at_cap.len(), cap);
    fs::write(&detail_blob_path, &corrupt_at_cap)?;

    let lookup_at_cap = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_with_budget_and_observer(
            &fixture.root,
            &source_files,
            &proof,
            bounded_budget,
            &super::NoopLookupObserver,
        )?;
    assert_eq!(lookup_at_cap.report.matched_layers.len(), 2);
    assert_eq!(
        find_fallback_reason(&lookup_at_cap.report, &detail_canon),
        Some("corrupt_or_missing_blob")
    );

    let rewarm_at_cap = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage_with_budget_and_observer(
            &live_rewarm,
            bounded_budget,
            &super::NoopWarmObserver,
        )?;
    assert_eq!(rewarm_at_cap.stats.reused_layers, 3);
    assert_eq!(rewarm_at_cap.stats.generated_layers, 0);
    assert_eq!(rewarm_at_cap.stats.skipped_layers, 0);
    assert_eq!(fs::read(&detail_record_path)?, saved_record_bytes);
    assert_eq!(fs::read(&detail_blob_path)?, saved_blob_bytes);
    drop(rewarm_at_cap);
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);

    // Subcase C: strict boundary actual_len == cap + 1 skips without overwriting the blob.
    let over_cap_corrupt = vec![0x5Au8; cap + 1];
    fs::write(&detail_blob_path, &over_cap_corrupt)?;

    let rewarm_over_cap = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage_with_budget_and_observer(
            &live_rewarm,
            bounded_budget,
            &super::NoopWarmObserver,
        )?;
    assert_eq!(rewarm_over_cap.stats.reused_layers, 2);
    assert_eq!(rewarm_over_cap.stats.generated_layers, 0);
    assert_eq!(rewarm_over_cap.stats.skipped_layers, 1);
    assert_eq!(
        fs::read(&detail_blob_path)?,
        over_cap_corrupt,
        "blob strictly exceeding warm verification cap must not be overwritten"
    );
    drop(rewarm_over_cap);

    // Subcase D: digest-valid CAS blob with mismatched smaller record byte_size replaces only the record.
    fs::write(&detail_blob_path, &saved_blob_bytes)?;
    let mut mismatched_record: LayerMirrorRecord = serde_json::from_slice(&saved_record_bytes)?;
    mismatched_record.byte_size = saved_blob_bytes.len() as u64 - 1;
    mismatched_record.created_at_unix_secs = 1_700_000_000;
    mismatched_record.integrity = mismatched_record.compute_integrity()?;
    mismatched_record.validate()?;
    write_file_atomic(
        &detail_record_path,
        &serde_json::to_vec_pretty(&mismatched_record)?,
    )?;

    let lookup_mismatched = lookup_mirrors(&fixture)?;
    assert_eq!(lookup_mismatched.report.matched_layers.len(), 2);
    assert_eq!(
        find_fallback_reason(&lookup_mismatched.report, &detail_canon),
        Some("corrupt_or_missing_blob")
    );

    let rewarm_mismatched = fixture
        .mirror_store()
        .warm_mirrors_for_sealed_stage_with_budget_and_observer(
            &live_rewarm,
            bounded_budget,
            &super::NoopWarmObserver,
        )?;
    assert_eq!(rewarm_mismatched.stats.reused_layers, 2);
    assert_eq!(rewarm_mismatched.stats.generated_layers, 1);
    assert_eq!(rewarm_mismatched.stats.skipped_layers, 0);
    drop(rewarm_mismatched);

    let repaired_record: LayerMirrorRecord =
        serde_json::from_slice(&fs::read(&detail_record_path)?)?;
    repaired_record.validate()?;
    assert_eq!(repaired_record.byte_size, saved_blob_bytes.len() as u64);
    assert_eq!(repaired_record.blob_id, detail_entry.blob_id);
    assert_eq!(fs::read(&detail_blob_path)?, saved_blob_bytes);
    assert_eq!(lookup_mirrors(&fixture)?.report.matched_layers.len(), 3);
    Ok(())
}

fn run_restoration_under_unchanged_record_scenario(
    project_name: &str,
    tag: &str,
    mutation: CasMutationKind,
) -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create(project_name, 0.0, tag)?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_entry = mirrors[&detail_rel].clone();
    let detail_record_path = fixture
        .mirror_store()
        .mirror_record_path(detail_entry.mirror_key);
    let detail_blob_path = shared_blob_path(&fixture.layout(), &detail_entry.blob_id);

    let (saved_record_bytes, saved_blob_bytes) =
        rewrite_detail_mirror_with_old_timestamp(&fixture, &detail_record_path, &detail_blob_path)?;

    match mutation {
        CasMutationKind::Delete => {
            fs::remove_file(&detail_blob_path)?;
            assert!(!detail_blob_path.exists());
        }
        CasMutationKind::FlipByte => {
            let mut corrupt_blob_bytes = saved_blob_bytes.clone();
            corrupt_blob_bytes[0] ^= 0xFF;
            assert_eq!(corrupt_blob_bytes.len(), saved_blob_bytes.len());
            fs::write(&detail_blob_path, &corrupt_blob_bytes)?;
        }
        CasMutationKind::AppendByte => {
            let mut corrupt_blob_bytes = saved_blob_bytes.clone();
            corrupt_blob_bytes.push(0x5A);
            assert_eq!(corrupt_blob_bytes.len(), saved_blob_bytes.len() + 1);
            fs::write(&detail_blob_path, &corrupt_blob_bytes)?;
        }
    }

    let (paused_tx, paused_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let observer = PauseOnLayerAfterStepAObserver {
        target_relative: detail_rel.clone(),
        paused: AtomicBool::new(false),
        paused_tx,
        release_rx: Arc::new(Mutex::new(release_rx)),
    };

    let worker_root = fixture.root.clone();
    let worker_scene_path = fixture.scene_path.clone();
    let worker_a = std::thread::spawn(move || -> Result<_> {
        let live = LiveStage::open_project_document(&worker_scene_path, &worker_root)?;
        LayerMirrorStore::with_qualification(&worker_root, eligible_all_layers_qualification())
            .warm_mirrors_for_sealed_stage_with_budget_and_observer(
                &live,
                DEFAULT_LAYER_MIRROR_BUDGET,
                &observer,
            )
    });

    let paused_layer = paused_rx
        .recv()
        .expect("worker A paused on detail.usda after step A");
    assert_eq!(paused_layer, detail_rel);

    // Restore only the CAS blob bytes under the cache lock without touching the record JSON.
    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let mut staged_restore = shared_store.stage_temp_object(
        &saved_blob_bytes,
        DEFAULT_LAYER_MIRROR_BUDGET.max_artifact_bytes,
    )?;
    let restored_blob = with_cache_lock(&fixture.root, "layer-mirror", || {
        shared_store.publish_staged_object_locked(
            &mut staged_restore,
            DEFAULT_LAYER_MIRROR_BUDGET.max_artifact_bytes,
        )
    })?;
    assert_eq!(restored_blob, Some(detail_entry.blob_id.clone()));

    release_tx
        .send(())
        .expect("release worker A after CAS blob restoration");
    let prepared = worker_a.join().expect("worker A did not panic")?;

    assert_eq!(
        fs::read(&detail_record_path)?,
        saved_record_bytes,
        "valid mirror record JSON must remain byte-identical when CAS blob is restored"
    );
    assert_eq!(prepared.stats.reused_layers, 3);
    assert_eq!(prepared.stats.generated_layers, 0);
    assert_eq!(prepared.stats.skipped_layers, 0);
    assert_eq!(prepared.pin_ids().len(), 3);
    assert!(prepared.blob_ids.contains(&detail_entry.blob_id));

    let gc = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc.aborted_reason.is_none());
    assert!(
        shared_store.contains(&detail_entry.blob_id)?,
        "restored blob must remain protected by active prepared pins during zero-extra GC"
    );
    Ok(())
}

#[test]
fn concurrent_missing_cas_blob_restored_under_unchanged_record_is_reused_verbatim() -> Result<()> {
    run_restoration_under_unchanged_record_scenario(
        "Concurrent Missing Blob Restored",
        "restored-missing-v1",
        CasMutationKind::Delete,
    )
}

#[test]
fn concurrent_corrupt_cas_blob_restored_under_unchanged_record_is_reused_verbatim() -> Result<()> {
    run_restoration_under_unchanged_record_scenario(
        "Concurrent Corrupt Blob Restored",
        "restored-corrupt-v1",
        CasMutationKind::FlipByte,
    )
}

#[test]
fn concurrent_in_budget_length_changing_cas_restoration_reuses_record_verbatim() -> Result<()> {
    run_restoration_under_unchanged_record_scenario(
        "Concurrent Length Changed Blob Restored",
        "restored-length-v1",
        CasMutationKind::AppendByte,
    )
}

#[test]
fn lookup_in_materialized_root_reuses_content_matched_mirrors_and_rejects_escapes_and_mismatches()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Materialized Root Lookup", 0.0, "hist-v1")?;
    configure_git_repo(&fixture.root);
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "commit v1"]);

    let repo = Repository::open(&fixture.root)?;
    let v1_head = repo.head()?.context("missing v1 HEAD commit")?.id().clone();

    let (_v1_desc, _v1_id, v1_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(v1_mirrors.len(), 3);

    // Advance the active working tree so v1 only exists in Git history while
    // its content-addressed mirrors remain retained in `.usdhub/cache/`.
    fixture.write_detail_layer(4.0, "hist-v2")?;
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "commit v2"]);

    let materialized_dir = tempdir()?;
    repo.materialize_revision(&v1_head, materialized_dir.path())?;
    let materialized_root_canon = fs::canonicalize(materialized_dir.path())?;
    let materialized_scene = materialized_dir.path().join(scene_relative_path(&fixture));
    let materialized_assembly = materialized_dir
        .path()
        .join(mirror_relative_path(&fixture, "assembly.usda"));
    let materialized_detail = materialized_dir
        .path()
        .join(mirror_relative_path(&fixture, "detail.usda"));
    let materialized_scene_canon = fs::canonicalize(&materialized_scene)?;
    let materialized_assembly_canon = fs::canonicalize(&materialized_assembly)?;
    let materialized_detail_canon = fs::canonicalize(&materialized_detail)?;

    let source = PreparedDocumentSource::capture(&materialized_scene)?;
    let fingerprint = source.source_fingerprint()?;
    let lookup = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_in_root(
            materialized_dir.path(),
            source.source_files(),
            &fingerprint,
        )?;
    assert_eq!(lookup.report.matched_layers.len(), 3);
    assert!(lookup.report.fallback_reasons.is_empty());
    for layer_path in [
        &materialized_scene_canon,
        &materialized_assembly_canon,
        &materialized_detail_canon,
    ] {
        assert!(
            lookup
                .backing
                .layer(layer_path)
                .is_some_and(|layer| !layer.is_mapped()),
            "historical materialized layer {} must use owned immutable backing, not a memory mapping",
            layer_path.display()
        );
    }
    for matched in &lookup.report.matched_layers {
        let canonical_matched = fs::canonicalize(matched)?;
        assert!(
            canonical_matched.starts_with(&materialized_root_canon),
            "matched materialized layer {} must stay inside {}",
            canonical_matched.display(),
            materialized_root_canon.display()
        );
    }

    // Paths outside `materialized_root` (including active working-tree layers
    // with matching warmed mirrors and external `.usda` files) must be ignored.
    let external_dir = tempdir()?;
    let external_usda = external_dir.path().join("external.usda");
    fs::copy(&materialized_assembly, &external_usda)?;
    let external_canon = fs::canonicalize(&external_usda)?;
    let working_tree_assembly_canon = fs::canonicalize(&fixture.assembly_path)?;

    let mut augmented_files = source.source_files().clone();
    augmented_files.insert(
        working_tree_assembly_canon.clone(),
        SharedBuffer::new(fs::read(&working_tree_assembly_canon)?),
    );
    augmented_files.insert(
        external_canon.clone(),
        SharedBuffer::new(fs::read(&external_canon)?),
    );
    let scoped_lookup = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_in_root(
            materialized_dir.path(),
            &augmented_files,
            &fingerprint,
        )?;
    assert_eq!(scoped_lookup.report.matched_layers.len(), 3);
    assert!(
        !scoped_lookup
            .report
            .matched_layers
            .contains(&working_tree_assembly_canon),
        "active working-tree path outside materialized root must not be admitted"
    );
    assert!(
        !scoped_lookup
            .report
            .matched_layers
            .contains(&external_canon),
        "external file outside materialized root must not be admitted"
    );
    assert!(
        scoped_lookup
            .backing
            .layer(&working_tree_assembly_canon)
            .is_none()
    );
    assert!(scoped_lookup.backing.layer(&external_canon).is_none());

    // Passing a mismatched root rejects every materialized layer.
    let wrong_root_lookup = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_in_root(
            &fixture.root,
            source.source_files(),
            &fingerprint,
        )?;
    assert!(wrong_root_lookup.report.matched_layers.is_empty());
    assert!(wrong_root_lookup.backing.is_empty());

    // Tampering with source bytes against a stale proof must be rejected.
    let mut tampered_files = source.source_files().clone();
    let tampered_bytes =
        b"#usda 1.0\n(\n    defaultPrim = \"Tampered\"\n)\ndef Xform \"Tampered\" {}\n";
    let assembly_key = tampered_files
        .keys()
        .find(|path| {
            fs::canonicalize(path)
                .ok()
                .is_some_and(|canon| canon == materialized_assembly_canon)
        })
        .cloned()
        .context("materialized assembly key missing from captured source files")?;
    tampered_files.insert(assembly_key, SharedBuffer::new(tampered_bytes.to_vec()));
    let stale_proof_lookup = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_in_root(
            materialized_dir.path(),
            &tampered_files,
            &fingerprint,
        )?;
    assert_eq!(stale_proof_lookup.report.matched_layers.len(), 2);
    assert!(
        !stale_proof_lookup
            .report
            .matched_layers
            .contains(&materialized_assembly_canon)
    );
    assert_eq!(
        find_fallback_reason(&stale_proof_lookup.report, &materialized_assembly_canon),
        Some("source_proof_mismatch")
    );

    // Modifying a materialized layer to bytes without a persisted mirror falls
    // back for only that layer while reusing unchanged sibling mirrors.
    let modified_detail = fs::read_to_string(&materialized_detail)?.replace("hist-v1", "hist-v3");
    write_file_atomic(&materialized_detail, modified_detail.as_bytes())?;
    let modified_source = PreparedDocumentSource::capture(&materialized_scene)?;
    let modified_fingerprint = modified_source.source_fingerprint()?;
    let modified_lookup = fixture
        .mirror_store()
        .lookup_binary_backing_for_source_in_root(
            materialized_dir.path(),
            modified_source.source_files(),
            &modified_fingerprint,
        )?;
    assert_eq!(modified_lookup.report.matched_layers.len(), 2);
    assert!(
        modified_lookup
            .report
            .matched_layers
            .contains(&materialized_scene_canon)
    );
    assert!(
        modified_lookup
            .report
            .matched_layers
            .contains(&materialized_assembly_canon)
    );
    assert!(
        !modified_lookup
            .report
            .matched_layers
            .contains(&materialized_detail_canon)
    );
    assert_eq!(
        find_fallback_reason(&modified_lookup.report, &materialized_detail_canon),
        Some("mirror_missing")
    );
    Ok(())
}

#[test]
fn open_materialized_stage_reuses_retained_mirrors_and_falls_back_on_deleted_or_corrupt_cache()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Open Materialized Stage", 0.0, "commit-v1")?;
    configure_git_repo(&fixture.root);
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "commit v1"]);

    let repo = Repository::open(&fixture.root)?;
    let v1_head = repo.head()?.context("missing v1 HEAD commit")?.id().clone();

    let (_v1_desc, _v1_id, v1_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(v1_mirrors.len(), 3);

    // Move the active working tree forward so the historical commit differs
    // from working-tree files.
    fixture.write_detail_layer(6.0, "commit-v2")?;
    run_git(&fixture.root, &["add", "."]);
    run_git(&fixture.root, &["commit", "-m", "commit v2"]);
    let canonical_before = snapshot_canonical_files(&fixture)?;
    assert!(
        !Repository::open(&fixture.root)?
            .working_tree_status()?
            .dirty,
        "active working tree must start clean"
    );

    let materialized_dir = tempdir()?;
    repo.materialize_revision(&v1_head, materialized_dir.path())?;
    let materialized_scene = materialized_dir.path().join(scene_relative_path(&fixture));

    // Subcase A: matching retained mirrors in `.usdhub/cache/` are actually
    // admitted by `open_materialized_stage`.
    let (stage_mirrored, report_mirrored) = fixture
        .mirror_store()
        .open_materialized_stage(materialized_dir.path(), &materialized_scene)?;
    assert_eq!(
        report_mirrored.matched_layers.len(),
        3,
        "mirrored historical open must admit all 3 retained layers"
    );
    assert!(report_mirrored.fallback_reasons.is_empty());
    assert_eq!(read_stage_detail_tag(&stage_mirrored)?, "commit-v1");
    assert_eq!(snapshot_canonical_files(&fixture)?, canonical_before);
    assert!(
        !Repository::open(&fixture.root)?
            .working_tree_status()?
            .dirty
    );
    drop(stage_mirrored);

    // Subcase B1: corrupting one retained mirror CAS blob falls back for that
    // layer while still admitting intact siblings.
    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_blob_path = shared_blob_path(&fixture.layout(), &v1_mirrors[&detail_rel].blob_id);
    let mut corrupted = fs::read(&detail_blob_path)?;
    corrupted[0] ^= 0xFF;
    fs::write(&detail_blob_path, &corrupted)?;

    let materialized_detail_canon = fs::canonicalize(
        materialized_dir
            .path()
            .join(mirror_relative_path(&fixture, "detail.usda")),
    )?;
    let (stage_partial_corrupt, report_partial_corrupt) = fixture
        .mirror_store()
        .open_materialized_stage(materialized_dir.path(), &materialized_scene)?;
    assert_eq!(report_partial_corrupt.matched_layers.len(), 2);
    assert!(
        !report_partial_corrupt
            .matched_layers
            .contains(&materialized_detail_canon),
        "corrupted CAS blob for historical detail.usda must not be admitted"
    );
    assert_eq!(
        find_fallback_reason(&report_partial_corrupt, &materialized_detail_canon),
        Some("corrupt_or_missing_blob")
    );
    assert_eq!(read_stage_detail_tag(&stage_partial_corrupt)?, "commit-v1");
    drop(stage_partial_corrupt);

    // Subcase B2: corrupting all retained mirror CAS blobs falls back cleanly
    // with zero admitted layers.
    for record in v1_mirrors.values() {
        let blob_path = shared_blob_path(&fixture.layout(), &record.blob_id);
        fs::write(&blob_path, b"corrupt-all-historical-mirrors")?;
    }
    let (stage_corrupt_cache, report_corrupt_cache) = fixture
        .mirror_store()
        .open_materialized_stage(materialized_dir.path(), &materialized_scene)?;
    assert!(
        report_corrupt_cache.matched_layers.is_empty(),
        "fully corrupt mirror cache must admit zero layers"
    );
    assert_eq!(read_stage_detail_tag(&stage_corrupt_cache)?, "commit-v1");
    assert_eq!(snapshot_canonical_files(&fixture)?, canonical_before);
    assert!(
        !Repository::open(&fixture.root)?
            .working_tree_status()?
            .dirty
    );
    drop(stage_corrupt_cache);

    // Subcase C: deleting `.usdhub/cache/` falls back to canonical `.usda`
    // cleanly with zero admitted layers and without recreating cache state.
    let cache_dir = fixture.layout().cache_dir();
    fs::remove_dir_all(&cache_dir)?;
    assert!(!cache_dir.exists());

    let (stage_deleted_cache, report_deleted_cache) = fixture
        .mirror_store()
        .open_materialized_stage(materialized_dir.path(), &materialized_scene)?;
    assert!(
        report_deleted_cache.matched_layers.is_empty(),
        "deleted mirror cache must admit zero layers"
    );
    assert_eq!(read_stage_detail_tag(&stage_deleted_cache)?, "commit-v1");
    assert!(
        !cache_dir.exists(),
        "read-only materialized stage open must not recreate deleted cache directory"
    );
    assert_eq!(snapshot_canonical_files(&fixture)?, canonical_before);
    assert!(
        !Repository::open(&fixture.root)?
            .working_tree_status()?
            .dirty
    );
    Ok(())
}

#[test]
fn stray_and_corrupt_entries_in_layer_mirrors_do_not_abort_gc() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Stray And Corrupt Mirrors", 0.0, "rev1")?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let layout = fixture.layout();
    let mirrors_dir = layout.cache_layer_mirrors_dir();

    let desktop_ini = mirrors_dir.join("desktop.ini");
    let conflict_copy = mirrors_dir.join(format!("{} (1).json", "a".repeat(64)));
    let stray_subdir = mirrors_dir.join("sync-conflict-dir");
    let corrupt_json_record = mirrors_dir.join(format!("{}.json", "b".repeat(64)));
    let mismatched_key_record = mirrors_dir.join(format!("{}.json", "c".repeat(64)));

    fs::write(&desktop_ini, b"[.ShellClassInfo]\n")?;
    fs::write(&conflict_copy, b"cloud-sync-conflict")?;
    fs::create_dir(&stray_subdir)?;
    fs::write(&corrupt_json_record, b"{not valid json")?;
    let valid_record = mirrors.values().next().context("missing warmed mirror")?;
    fs::write(
        &mismatched_key_record,
        serde_json::to_vec_pretty(valid_record)?,
    )?;

    let report = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        report.aborted_reason.is_none(),
        "stray and corrupt mirror entries must not abort GC: {:?}",
        report.aborted_reason
    );
    assert!(desktop_ini.is_file(), "desktop.ini must be left untouched");
    assert!(
        conflict_copy.is_file(),
        "sync-conflict copy must be left untouched"
    );
    assert!(
        stray_subdir.is_dir(),
        "stray non-symlink subdirectory must be left untouched"
    );
    assert!(
        !corrupt_json_record.exists(),
        "corrupt hex mirror record must be removed by GC"
    );
    assert!(
        !mismatched_key_record.exists(),
        "key-mismatched hex mirror record must be removed by GC"
    );
    Ok(())
}

#[test]
fn collect_garbage_cleans_stale_pin_files_and_orphan_leases_while_preserving_active_pins()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Stale Pin Cleanup", 0.0, "rev1")?;
    let (_desc, _id, _mirrors) = warm_scene_ready(&fixture)?;
    let pins_dir = fixture.layout().cache_pins_dir();

    for _ in 0..10 {
        let lookup = lookup_mirrors(&fixture)?;
        assert_eq!(lookup.report.matched_layers.len(), 3);
    }

    let orphan_lease = pins_dir.join(format!("{}.lease", Uuid::new_v4()));
    fs::write(&orphan_lease, b"")?;

    let pin_entry_count = || -> Result<usize> {
        if !pins_dir.is_dir() {
            return Ok(0);
        }
        Ok(fs::read_dir(&pins_dir)?.count())
    };
    assert!(
        pin_entry_count()? >= 21,
        "repeated lookups plus orphan lease must create stale pin files before GC"
    );

    let active_pin = CachePinGuard::acquire(&fixture.root, Vec::new(), Vec::new())?;
    let active_json = pins_dir.join(format!("{}.json", active_pin.pin_id()));
    let active_lease = pins_dir.join(format!("{}.lease", active_pin.pin_id()));

    let gc_with_active = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_with_active.aborted_reason.is_none(),
        "GC with active pin failed: {:?}",
        gc_with_active.aborted_reason
    );
    assert!(active_json.is_file() && active_lease.is_file());
    assert!(
        !orphan_lease.exists(),
        "unlocked orphan lease must be swept"
    );
    assert_eq!(
        pin_entry_count()?,
        2,
        "only the active pin's .json and .lease files should remain"
    );

    drop(active_pin);
    let gc_after_drop = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_after_drop.aborted_reason.is_none(),
        "GC after pin release failed: {:?}",
        gc_after_drop.aborted_reason
    );
    assert_eq!(
        pin_entry_count()?,
        0,
        "all stale pin files must be cleaned once no pins are active"
    );
    Ok(())
}

fn write_synthetic_mirror_record(
    store: &LayerMirrorStore,
    seed: &[u8],
    blob_id: BlobId,
    byte_size: u64,
    created_at_unix_secs: u64,
) -> Result<(LayerMirrorRecord, PathBuf)> {
    let canonical_blake3 = HashDigest::new(*blake3::hash(seed).as_bytes());
    let mirror_key = HashDigest::new(layer_mirror_key(
        *canonical_blake3.as_bytes(),
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ));
    let mut record = LayerMirrorRecord {
        schema_version: LAYER_MIRROR_RECORD_SCHEMA_VERSION,
        mirror_key,
        canonical_blake3,
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        blob_id,
        byte_size,
        created_at_unix_secs,
        integrity: HashDigest::new([0; 32]),
    };
    record.integrity = record.compute_integrity()?;
    record.validate()?;
    let dir = store.layout().cache_layer_mirrors_dir();
    fs::create_dir_all(&dir)?;
    let path = store.mirror_record_path(mirror_key);
    fs::write(&path, serde_json::to_vec_pretty(&record)?)?;
    Ok((record, path))
}

#[test]
fn extra_layer_mirror_gc_enforces_default_cap_byte_budget_and_newest_first_eviction() -> Result<()>
{
    // Part A: newest-first eviction ordering and explicit byte-budget cap.
    let fixture = ThreeLayerSceneFixture::create("Extra Mirror Budgets", 0.0, "rev1")?;
    let store = fixture.mirror_store();
    let layout = fixture.layout();

    let (old_rec, old_path) =
        write_synthetic_mirror_record(&store, b"layer-old", BlobId("1".repeat(64)), 1_000, 100)?;
    let (mid_rec, mid_path) =
        write_synthetic_mirror_record(&store, b"layer-mid", BlobId("2".repeat(64)), 1_000, 200)?;
    let (new_rec, new_path) =
        write_synthetic_mirror_record(&store, b"layer-new", BlobId("3".repeat(64)), 1_000, 300)?;

    let mut reachable_count = BTreeSet::new();
    let removable_count = collect_layer_mirror_gc_plan(&layout, &mut reachable_count, 2, u64::MAX)?;
    assert_eq!(removable_count, vec![old_path.clone()]);
    assert!(reachable_count.contains(&new_rec.blob_id));
    assert!(reachable_count.contains(&mid_rec.blob_id));
    assert!(!reachable_count.contains(&old_rec.blob_id));

    let mut reachable_bytes = BTreeSet::new();
    let removable_bytes = collect_layer_mirror_gc_plan(&layout, &mut reachable_bytes, 10, 2_000)?;
    assert_eq!(removable_bytes, vec![old_path]);
    assert!(reachable_bytes.contains(&new_rec.blob_id));
    assert!(reachable_bytes.contains(&mid_rec.blob_id));
    assert!(!reachable_bytes.contains(&old_rec.blob_id));

    let mut reachable_one_byte_cap = BTreeSet::new();
    let removable_tight =
        collect_layer_mirror_gc_plan(&layout, &mut reachable_one_byte_cap, 10, 1_500)?;
    let mut expected_tight = vec![mid_path, store.mirror_record_path(old_rec.mirror_key)];
    expected_tight.sort();
    assert_eq!(removable_tight, expected_tight);
    assert!(reachable_one_byte_cap.contains(&new_rec.blob_id));
    assert!(!reachable_one_byte_cap.contains(&mid_rec.blob_id));
    assert!(!reachable_one_byte_cap.contains(&old_rec.blob_id));
    fs::remove_file(&new_path)?;
    fs::remove_file(store.mirror_record_path(mid_rec.mirror_key))?;
    fs::remove_file(store.mirror_record_path(old_rec.mirror_key))?;

    // Part B: default GcPolicy retains unreferenced extra mirrors within the
    // default budget, whereas zero-extra GcPolicy sweeps them.
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    fixture.cache_store().retire_scene(fixture.scene_id)?;
    let revisions_dir = layout.cache_revisions_dir();
    if revisions_dir.is_dir() {
        fs::remove_dir_all(&revisions_dir)?;
    }

    let gc_default = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(gc_default.aborted_reason.is_none());
    let shared_store = FilesystemBlobStore::new(layout.shared_cache_objects_dir())?;
    for record in mirrors.values() {
        assert!(
            store.mirror_record_path(record.mirror_key).is_file(),
            "default GC policy must retain unreferenced extra layer mirrors within budget"
        );
        assert!(
            shared_store.contains(&record.blob_id)?,
            "default GC policy must retain blobs rooted by extra layer mirrors"
        );
    }

    let gc_zero_extra = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc_zero_extra.aborted_reason.is_none());
    for record in mirrors.values() {
        assert!(
            !store.mirror_record_path(record.mirror_key).exists(),
            "zero-extra GC policy must evict unreferenced layer mirrors"
        );
        assert!(
            !shared_store.contains(&record.blob_id)?,
            "zero-extra GC policy must sweep unreferenced mirror blobs"
        );
    }
    Ok(())
}

#[cfg(any(windows, unix))]
#[test]
fn operational_read_failure_on_layer_mirror_record_aborts_gc_and_preserves_records_and_blobs()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Operational Mirror Read Failure", 0.0, "rev1")?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let store = fixture.mirror_store();
    let layout = fixture.layout();

    fixture.cache_store().retire_scene(fixture.scene_id)?;
    let revisions_dir = layout.cache_revisions_dir();
    if revisions_dir.is_dir() {
        fs::remove_dir_all(&revisions_dir)?;
    }

    let detail_rel = mirror_relative_path(&fixture, "detail.usda");
    let detail_record = mirrors[&detail_rel].clone();
    let locked_record_path = store.mirror_record_path(detail_record.mirror_key);

    #[cfg(windows)]
    let _read_blocker = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_record_path)
            .context("open mirror record with exclusive share_mode(0)")?
    };

    #[cfg(unix)]
    struct PermissionRestoreGuard {
        path: PathBuf,
        original_mode: u32,
    }
    #[cfg(unix)]
    impl Drop for PermissionRestoreGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.original_mode));
        }
    }
    #[cfg(unix)]
    let _read_blocker = {
        use std::os::unix::fs::PermissionsExt;
        let original_mode = fs::metadata(&locked_record_path)?.permissions().mode();
        fs::set_permissions(&locked_record_path, fs::Permissions::from_mode(0o000))?;
        PermissionRestoreGuard {
            path: locked_record_path.clone(),
            original_mode,
        }
    };

    let report = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(
        report.aborted_reason.is_some(),
        "operational read failure on a mirror record must abort GC conservatively"
    );
    assert_eq!(report.removed_blobs, 0);
    assert_eq!(report.removed_revisions, 0);

    drop(_read_blocker);

    let shared_store = FilesystemBlobStore::new(layout.shared_cache_objects_dir())?;
    for record in mirrors.values() {
        let record_path = store.mirror_record_path(record.mirror_key);
        assert!(
            record_path.is_file(),
            "aborted GC must preserve all mirror records ({})",
            record_path.display()
        );
        assert!(
            shared_store.contains(&record.blob_id)?,
            "aborted GC must preserve all shared CAS blobs ({})",
            record.blob_id.0
        );
    }

    let after_unlock = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        after_unlock.aborted_reason.is_none(),
        "GC should succeed once operational read blocker clears: {:?}",
        after_unlock.aborted_reason
    );
    Ok(())
}

#[test]
fn proven_malformed_and_oversized_layer_mirror_records_are_swept_without_aborting_gc() -> Result<()>
{
    let fixture = ThreeLayerSceneFixture::create("Malformed Oversized Mirrors", 0.0, "rev1")?;
    let (_desc, _id, mirrors) = warm_scene_ready(&fixture)?;
    let store = fixture.mirror_store();
    let layout = fixture.layout();
    let mirrors_dir = layout.cache_layer_mirrors_dir();

    let malformed_record = mirrors_dir.join(format!("{}.json", "d".repeat(64)));
    let oversized_record = mirrors_dir.join(format!("{}.json", "e".repeat(64)));
    fs::write(&malformed_record, b"{truncated-json")?;
    let oversized_bytes = vec![b' '; (super::MAX_LAYER_MIRROR_RECORD_BYTES as usize) + 1];
    fs::write(&oversized_record, &oversized_bytes)?;

    let report = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        report.aborted_reason.is_none(),
        "proven malformed/oversized mirror records must not abort GC: {:?}",
        report.aborted_reason
    );
    assert!(
        !malformed_record.exists(),
        "proven malformed mirror record must be removed"
    );
    assert!(
        !oversized_record.exists(),
        "proven oversized mirror record must be removed"
    );

    let shared_store = FilesystemBlobStore::new(layout.shared_cache_objects_dir())?;
    for record in mirrors.values() {
        assert!(
            store.mirror_record_path(record.mirror_key).is_file(),
            "valid mirror record must remain intact"
        );
        assert!(
            shared_store.contains(&record.blob_id)?,
            "valid shared CAS blob must remain intact"
        );
    }
    Ok(())
}

#[test]
fn outside_lock_streaming_verification_and_staging_run_while_project_lock_is_held() -> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Concurrent Lock Availability", 0.0, "rev1")?;
    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let revision_store = crate::cache::retention::ImmutableRevisionStore::new(&fixture.root);

    let existing_payload = vec![0x3Cu8; 2 * 1024 * 1024 + 97];
    let existing_blob = shared_store.put(&existing_payload)?;
    let staged_payload = vec![0xA5u8; 1024 * 1024 + 31];

    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder_root = fixture.root.clone();
    let lock_holder = std::thread::spawn(move || -> Result<()> {
        with_cache_lock(&holder_root, "concurrent-holder", || {
            locked_tx
                .send(())
                .expect("signal project.lock acquired by holder");
            release_rx
                .recv()
                .expect("wait for outside-lock operations to finish");
            Ok(())
        })
    });

    locked_rx
        .recv()
        .expect("project.lock is held by background thread");

    // Both streaming verification (direct and revision preverify) and temp staging
    // must complete cleanly without blocking on `project.lock`.
    let (verified_outcome, verified_evidence) = shared_store
        .verify_bounded_with_evidence(&existing_blob, MAX_LAYER_MIRROR_ARTIFACT_BYTES)?;
    assert_eq!(
        verified_outcome,
        crate::cache::blobs::BoundedBlobVerifyOutcome::Valid
    );
    assert_eq!(
        verified_evidence.map(|ev| ev.len()),
        Some(existing_payload.len() as u64)
    );
    let preverified =
        revision_store.preverify_binary_mirror_blobs(std::slice::from_ref(&existing_blob))?;
    let mut staged =
        shared_store.stage_temp_object(&staged_payload, MAX_LAYER_MIRROR_ARTIFACT_BYTES)?;

    release_tx
        .send(())
        .expect("release project.lock after outside-lock work completed");
    lock_holder.join().expect("lock holder thread succeeded")?;

    // Once `project.lock` is released, O(1) locked publish completes cleanly.
    let published_id = with_cache_lock(&fixture.root, "publish-staged", || {
        shared_store.publish_staged_object_locked(&mut staged, MAX_LAYER_MIRROR_ARTIFACT_BYTES)
    })?
    .context("staged blob should publish under project.lock")?;
    assert!(shared_store.contains(&published_id)?);
    drop(preverified);
    Ok(())
}
