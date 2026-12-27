use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use image::RgbaImage;
use openusd::sdf;
use openusd::vt;
use openusd_schemas::shade::{Connectable, Material, MaterialBindingAPI, Shader};
use tempfile::{TempDir, tempdir};
use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, layer_mirror_key};
use usd_model::{BlobId, HashDigest};
use usd_project::{
    ProjectId, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, StorageKey,
};
use uuid::Uuid;

use super::{
    GenerationPublishObserver, SceneCacheDescriptorV3, SceneCacheStore,
    build_and_publish_managed_scene_cache_generation,
    build_and_publish_managed_scene_cache_generation_with_delta,
    build_and_publish_managed_scene_cache_generation_with_observer,
    build_and_publish_scene_cache_generation_inner,
};
use crate::cache::ProjectCacheTarget;
use crate::cache::blobs::{BlobStore, FilesystemBlobStore};
use crate::cache::contract::{SceneCacheIndex, SceneCacheState, SceneSpatialIndex};
use crate::cache::gc::{GcPolicy, collect_garbage};
use crate::cache::hydration::default_project_cache_config_hash;
use crate::cache::identity::scene_revision_identity_from_snapshot;
use crate::cache::layer_mirror::policy::fixtures::eligible_all_layers_qualification;
use crate::cache::retention::{
    CachePinGuard, ImmutableRevisionStore, OptionalMirrorRootAttachment, RetainedRevisionRecord,
};
use crate::cache::scene::build::build_scene_cache_index_from_snapshot;
use crate::project::assets::closure::target_content_hash;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::scene::authoring::author_scene_atomic;
use crate::project::storage::{ProjectStorageLayout, install_managed_ignore};

struct BarrierPublishObserver {
    built_tx: mpsc::Sender<()>,
    release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl GenerationPublishObserver for BarrierPublishObserver {
    fn before_publish(&self, _project_root: &Path) {
        self.built_tx
            .send(())
            .expect("CAS test worker reached publish barrier");
        self.release_rx
            .lock()
            .expect("CAS test release lock is not poisoned")
            .recv()
            .expect("CAS test publish barrier released");
    }
}

#[test]
fn managed_runtime_publisher_rejects_intervening_same_generation_update() -> Result<()> {
    let directory = tempdir()?;
    usd_git::Repository::init(directory.path())?;
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Runtime CAS snapshot",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("scene")?,
            display_name: "Scene".to_owned(),
        }],
        Vec::new(),
    );
    crate::project::catalog::manifest_store::ManifestStore::write_manifest_atomic(
        directory.path(),
        &manifest,
    )?;
    crate::project::scene::authoring::author_scene_atomic(directory.path(), scene_id)?;

    let config_hash = HashDigest::new([9; HashDigest::BYTE_LEN]);
    let store = SceneCacheStore::new(directory.path());
    let generation = store.advance_generation(scene_id, config_hash)?;
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, generation, config_hash);
    descriptor.state = SceneCacheState::Partial;
    store.publish_descriptor(&descriptor)?;

    let (built_tx, built_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let observer = BarrierPublishObserver {
        built_tx,
        release_rx: Arc::new(Mutex::new(release_rx)),
    };

    let root = directory.path().to_path_buf();
    let worker_descriptor = descriptor.clone();
    let worker = std::thread::spawn(move || {
        build_and_publish_managed_scene_cache_generation_with_observer(
            &root,
            &worker_descriptor,
            &observer,
        )
    });

    built_rx
        .recv()
        .expect("runtime publisher built from its snapshot");
    let mut winner = descriptor.clone();
    winner.prim_count = 4;
    winner.prim_count_ready = true;
    store.publish_descriptor(&winner)?;
    release_tx.send(()).expect("CAS test worker can resume");

    let result = worker
        .join()
        .expect("runtime publisher thread did not panic")?;

    assert!(result.is_none(), "stale runtime build must lose the CAS");
    let current = store.load_descriptor(scene_id)?.expect("winner survives");
    assert_eq!(current.prim_count, 4);
    assert!(current.prim_count_ready);
    Ok(())
}

#[test]
fn managed_runtime_publisher_preserves_pre_capture_same_generation_evolution() -> Result<()> {
    let directory = tempdir()?;
    usd_git::Repository::init(directory.path())?;
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Runtime CAS merge",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("scene")?,
            display_name: "Scene".to_owned(),
        }],
        Vec::new(),
    );
    crate::project::catalog::manifest_store::ManifestStore::write_manifest_atomic(
        directory.path(),
        &manifest,
    )?;
    crate::project::scene::authoring::author_scene_atomic(directory.path(), scene_id)?;

    let config_hash = HashDigest::new([7; HashDigest::BYTE_LEN]);
    let store = SceneCacheStore::new(directory.path());
    let generation = store.advance_generation(scene_id, config_hash)?;
    let mut stale = SceneCacheDescriptorV3::invalidated(scene_id, generation, config_hash);
    stale.state = SceneCacheState::Partial;
    store.publish_descriptor(&stale)?;

    let mut evolved = stale.clone();
    evolved.prim_count = 4;
    evolved.prim_count_ready = true;
    evolved.cacheable_count = 2;
    store.publish_descriptor(&evolved)?;

    let caller_source_content_hash = target_content_hash(
        directory.path(),
        &ProjectCacheTarget::Scene {
            id: scene_id.to_string(),
        },
    )?;
    let mut caller_descriptor = stale;
    caller_descriptor.source_content_hash = Some(caller_source_content_hash);
    build_and_publish_managed_scene_cache_generation(directory.path(), &caller_descriptor)?
        .expect("compatible same-generation evolution remains publishable");

    let published = store
        .load_descriptor(scene_id)?
        .expect("rebased descriptor is published");
    assert_eq!(published.state, SceneCacheState::Partial);
    assert!(published.prim_count_ready);
    assert_eq!(
        published.source_content_hash,
        Some(caller_source_content_hash)
    );
    Ok(())
}

#[test]
fn scene_owned_builder_persists_material_and_texture_blob_references() -> Result<()> {
    let directory = tempdir()?;
    usd_git::Repository::init(directory.path())?;
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Scene payload coverage",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("scene")?,
            display_name: "Scene".to_owned(),
        }],
        Vec::new(),
    );
    crate::project::catalog::manifest_store::ManifestStore::write_manifest_atomic(
        directory.path(),
        &manifest,
    )?;
    let scene_path =
        crate::project::scene::authoring::author_scene_atomic(directory.path(), scene_id)?;
    let texture_path = directory.path().join("scene-diffuse.png");
    RgbaImage::from_pixel(1, 1, image::Rgba([48, 96, 192, 255])).save(&texture_path)?;
    let stage = openusd::usd::Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(scene_path.to_string_lossy().as_ref())?;

    let material = Material::define(&stage, "/SceneRoot/Materials/Mat")?;
    let texture = Shader::define(&stage, "/SceneRoot/Materials/Mat/Texture")?;
    texture
        .node_def()
        .create_id_attr()?
        .set(vt::Value::token("UsdUVTexture"))?;
    texture
        .create_input("file", "asset")?
        .set(vt::Value::AssetPath(
            texture_path.to_string_lossy().into_owned().into(),
        ))?;
    texture.create_output("rgb", "float3")?;
    let surface = Shader::define(&stage, "/SceneRoot/Materials/Mat/Surface")?;
    surface
        .node_def()
        .create_id_attr()?
        .set(vt::Value::token("UsdPreviewSurface"))?;
    surface
        .create_input("diffuseColor", "color3f")?
        .set_connections([sdf::path("/SceneRoot/Materials/Mat/Texture.outputs:rgb")?])?;
    surface
        .create_input("roughness", "float")?
        .set(vt::Value::Float(0.35))?;
    surface.create_output("surface", "token")?;
    material
        .create_surface_output()?
        .set_connections([sdf::path(
            "/SceneRoot/Materials/Mat/Surface.outputs:surface",
        )?])?;

    let mesh = stage
        .define_prim("/SceneRoot/Renderable")?
        .set_type_name("Mesh")?;
    mesh.create_attribute("points", "point3f[]")?
        .set(vt::Value::Vec3fVec(vec![
            openusd::gf::Vec3f::from([0.0, 0.0, 0.0]),
            openusd::gf::Vec3f::from([1.0, 0.0, 0.0]),
            openusd::gf::Vec3f::from([0.0, 1.0, 0.0]),
        ]))?;
    mesh.create_attribute("faceVertexCounts", "int[]")?
        .set(vt::Value::IntVec(vec![3]))?;
    mesh.create_attribute("faceVertexIndices", "int[]")?
        .set(vt::Value::IntVec(vec![0, 1, 2]))?;
    MaterialBindingAPI::apply(&mesh)?.bind(sdf::path("/SceneRoot/Materials/Mat")?)?;
    let temporary = scene_path.with_extension("payload.usda");
    stage
        .root_layer()
        .export(temporary.to_string_lossy().as_ref())?;
    fs::rename(temporary, &scene_path)?;

    let descriptor = SceneCacheDescriptorV3::invalidated(
        scene_id,
        1,
        HashDigest::new([11; HashDigest::BYTE_LEN]),
    );
    let index = super::build_and_publish_scene_cache_generation(directory.path(), &descriptor)?;
    let entry = index
        .entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.kind,
                crate::cache::contract::SceneCacheEntryKind::OwnedPrim { prim_path }
                    if prim_path == "/SceneRoot/Renderable"
            )
        })
        .expect("Scene mesh cache entry");
    let material_ref = entry.material.as_ref().expect("material blob reference");
    let store = SceneCacheStore::new(directory.path()).object_store(scene_id)?;
    let material_bytes = store
        .get(&material_ref.blob_id)?
        .expect("material blob persisted");
    let material: crate::document::runtime::payload::RuntimeMaterialBlob =
        serde_json::from_slice(&material_bytes)?;
    material.validate()?;
    let texture_id = material
        .textures
        .base_color
        .as_ref()
        .expect("base-color texture reference");
    let texture_bytes = store
        .get(&usd_model::BlobId(texture_id.clone()))?
        .expect("texture blob persisted");
    assert_eq!(&texture_bytes[..4], b"NTEX");
    // The CPU warmer uses an edge-clamp sampler but stores the USD default
    // black-border intent for a cache reader on capable hardware.
    assert_eq!(texture_bytes[7], 16);
    let texture = crate::document::runtime::payload::RuntimeTexturePayload::decode(&texture_bytes)?;
    assert_eq!(texture.authored_black_axes(), [true, true]);
    assert_eq!(
        texture.clone().into_image(None)?.data,
        Some(vec![48, 96, 192, 255])
    );
    let mut images = bevy::asset::Assets::<bevy::image::Image>::default();
    let mut metadata = usd_bevy::route::material::UsdTextureCache::default();
    let mut previous_bytes = texture_bytes.clone();
    for _ in 0..3 {
        let decoded =
            crate::document::runtime::payload::RuntimeTexturePayload::decode(&previous_bytes)?;
        let axes = decoded.authored_black_axes();
        let handle = images.add(decoded.into_image(None)?);
        metadata.remember_authored_black_border(&handle, axes);
        // Activation invalidates path aliases, not metadata for a still-live image.
        metadata.replace_active_archives([]);
        let encoded = crate::document::runtime::payload::RuntimeTexturePayload::from_image(
            images.get(&handle).unwrap(),
            metadata.authored_black_border(&handle),
        )
        .expect("supported hydrated image")
        .encode()?;
        assert_eq!(encoded, texture_bytes);
        previous_bytes = encoded;
        let _ = images.remove(handle.id());
        metadata.prune_authored_black_borders(&images);
        assert_eq!(metadata.authored_black_border(&handle), [false; 2]);
    }
    Ok(())
}

struct ThreeLayerSceneFixture {
    _tempdir: TempDir,
    root: PathBuf,
    scene_id: SceneId,
    scene_path: PathBuf,
    detail_path: PathBuf,
}

impl ThreeLayerSceneFixture {
    fn create(name: &str, detail_offset: f32, detail_tag: &str) -> Result<Self> {
        let tempdir = tempdir()?;
        let root = tempdir.path().join("project");
        fs::create_dir_all(&root)?;
        usd_git::Repository::init(&root)?;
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
            detail_path,
        };
        fixture.write_detail_layer(detail_offset, detail_tag)?;
        write_file_atomic(
            &assembly_path,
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
        let root_content = format!(
            "#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n    metersPerUnit = 1\n    upAxis = \"Y\"\n)\n\ndef Xform \"SceneRoot\" (\n    customData = {{\n        int \"usdhub:schemaVersion\" = 2\n        string \"usdhub:sceneId\" = \"{scene_id}\"\n    }}\n)\n{{\n    def Xform \"AssemblyRef\" (\n        references = @./assembly.usda@\n    )\n    {{\n    }}\n}}\n",
            scene_id = fixture.scene_id,
        );
        write_file_atomic(&fixture.scene_path, root_content.as_bytes())?;
        Ok(fixture)
    }

    fn write_detail_layer(&self, offset: f32, tag: &str) -> Result<()> {
        let content = format!(
            "#usda 1.0\n(\n    defaultPrim = \"DetailGroup\"\n)\n\ndef Xform \"DetailGroup\"\n{{\n    def Mesh \"DetailMesh\"\n    {{\n        int[] faceVertexCounts = [3]\n        int[] faceVertexIndices = [0, 1, 2]\n        point3f[] points = [({offset}, 0, 0), ({x1}, 0, 0), ({offset}, 1, 0)]\n        string userProperties:tag = \"{tag}\"\n    }}\n}}\n",
            x1 = offset + 1.0,
        );
        write_file_atomic(&self.detail_path, content.as_bytes())
    }

    fn layout(&self) -> ProjectStorageLayout {
        ProjectStorageLayout::new(&self.root)
    }

    fn cache_store(&self) -> SceneCacheStore {
        SceneCacheStore::new(&self.root)
    }

    fn detail_relative_path(&self) -> String {
        let rel_scene = self
            .scene_path
            .parent()
            .expect("scene directory")
            .strip_prefix(&self.root)
            .expect("scene directory inside project root");
        rel_scene
            .join("detail.usda")
            .to_string_lossy()
            .replace('\\', "/")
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

fn revision_binary_mirrors_path(store: &ImmutableRevisionStore, revision_key: &str) -> PathBuf {
    store.revision_dir(revision_key).join("binary-mirrors.json")
}

fn mirror_record_path(layout: &ProjectStorageLayout, mirror_key: HashDigest) -> PathBuf {
    layout
        .cache_layer_mirrors_dir()
        .join(format!("{}.json", mirror_key.to_hex()))
}

fn read_layer_mirror_blobs(fixture: &ThreeLayerSceneFixture) -> Result<BTreeMap<String, BlobId>> {
    let layout = fixture.layout();
    let assembly_path = fixture
        .scene_path
        .parent()
        .context("scene directory missing")?
        .join("assembly.usda");
    let mut blobs = BTreeMap::new();
    for path in [&fixture.scene_path, &assembly_path, &fixture.detail_path] {
        let relative = path
            .strip_prefix(&fixture.root)?
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let mirror_key = HashDigest::new(layer_mirror_key(
            *blake3::hash(&bytes).as_bytes(),
            BINARY_BACKING_RECIPE_ID,
            LAYER_MIRROR_CONTEXT_ID,
        ));
        let record_path = mirror_record_path(&layout, mirror_key);
        let json: serde_json::Value = serde_json::from_slice(
            &fs::read(&record_path).with_context(|| format!("read {}", record_path.display()))?,
        )?;
        let blob_id: BlobId = serde_json::from_value(json["blob_id"].clone())
            .with_context(|| format!("decode blob_id for layer {relative}"))?;
        blobs.insert(relative, blob_id);
    }
    Ok(blobs)
}

fn warm_scene_ready(
    fixture: &ThreeLayerSceneFixture,
) -> Result<(SceneCacheDescriptorV3, BTreeMap<String, BlobId>)> {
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
    let mirrors = read_layer_mirror_blobs(fixture)?;
    Ok((published, mirrors))
}

#[test]
fn rapid_saves_rev1_late_worker_cannot_overwrite_rev2_pointer_and_preserves_leased_artifact()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Rapid Saves Race", 0.0, "rev1")?;
    let config_hash = default_project_cache_config_hash();
    let gen1 = fixture
        .cache_store()
        .advance_generation(fixture.scene_id, config_hash)?;
    let mut rev1_descriptor = fixture
        .cache_store()
        .load_descriptor(fixture.scene_id)?
        .context("missing rev1 pending descriptor")?;
    rev1_descriptor.state = SceneCacheState::Ready;

    let detail_rel = fixture.detail_relative_path();
    let rev1_detail_bytes = fs::read(&fixture.detail_path)?;
    let rev1_detail_digest = *blake3::hash(&rev1_detail_bytes).as_bytes();
    let rev1_detail_key = HashDigest::new(layer_mirror_key(
        rev1_detail_digest,
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ));

    let (built_tx, built_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let observer = BarrierPublishObserver {
        built_tx,
        release_rx: Arc::new(Mutex::new(release_rx)),
    };

    let worker_root = fixture.root.clone();
    let worker_descriptor = rev1_descriptor.clone();
    let worker = std::thread::spawn(move || {
        build_and_publish_scene_cache_generation_inner(
            &worker_root,
            &worker_descriptor,
            true,
            None,
            &eligible_all_layers_qualification(),
            &observer,
        )
    });

    built_rx
        .recv()
        .expect("rev1 worker paused at runtime publish barrier");

    let rev1_record_path = mirror_record_path(&fixture.layout(), rev1_detail_key);
    let rev1_detail_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&rev1_record_path)?)?;
    let rev1_detail_blob: BlobId = serde_json::from_value(rev1_detail_json["blob_id"].clone())
        .context("decode rev1 detail mirror blob_id")?;
    let reader_lease =
        CachePinGuard::acquire(&fixture.root, Vec::new(), vec![rev1_detail_blob.clone()])?;

    fixture.write_detail_layer(12.0, "rev2")?;
    let (rev2_desc, rev2_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(rev2_desc.state, SceneCacheState::Ready);
    assert!(rev2_desc.generation > gen1);

    release_tx.send(()).expect("release rev1 worker");

    let rev1_result = worker.join().expect("rev1 worker did not panic")?;
    assert!(rev1_result.is_none(), "stale rev1 build must be fenced");

    let current_desc = fixture
        .cache_store()
        .load_descriptor(fixture.scene_id)?
        .context("rev2 descriptor must remain published")?;
    assert_eq!(current_desc.generation, rev2_desc.generation);
    assert_eq!(current_desc.revision_identity, rev2_desc.revision_identity);
    let current_mirrors = read_layer_mirror_blobs(&fixture)?;
    assert_eq!(current_mirrors[&detail_rel], rev2_mirrors[&detail_rel]);

    let gc_report = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(gc_report.aborted_reason.is_none());

    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    assert!(
        shared_store.contains(&rev1_detail_blob)?,
        "leased rev1 immutable mirror blob must survive GC"
    );
    for blob_id in rev2_mirrors.values() {
        assert!(
            shared_store.contains(blob_id)?,
            "published rev2 mirror blob must survive GC"
        );
    }

    drop(reader_lease);
    Ok(())
}

fn shared_blob_path(root: &Path, blob_id: &BlobId) -> PathBuf {
    ProjectStorageLayout::new(root)
        .shared_cache_objects_dir()
        .join(&blob_id.0[..2])
        .join(format!("{}.blob", blob_id.0))
}

#[test]
fn missing_or_corrupt_optional_retained_mirror_preserves_valid_base_revision_and_gc_roots()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Optional Mirror Decoupling", 0.0, "rev1")?;
    let (rev1_desc, rev1_mirrors) = warm_scene_ready(&fixture)?;
    let rev1_digest = rev1_desc
        .revision_identity
        .context("missing rev1 revision identity")?;
    let rev1_key = rev1_digest.to_hex();

    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let rev1_mirrors_path = revision_binary_mirrors_path(&revision_store, &rev1_key);
    assert!(
        rev1_mirrors_path.is_file(),
        "expected retained revision binary-mirrors.json"
    );
    let rev1_record = revision_store
        .list_revisions()?
        .into_iter()
        .find(|record| record.revision_key == rev1_key)
        .context("missing rev1 retained revision record")?;
    assert_eq!(
        revision_store
            .load_revision_binary_mirror_roots(&rev1_record)?
            .len(),
        3
    );
    let rev1_identity = rev1_record.identity;

    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let unrelated_blob = shared_store.put(b"unrelated active reader blob")?;
    let unrelated_pin =
        CachePinGuard::acquire(&fixture.root, Vec::new(), vec![unrelated_blob.clone()])?;

    let detail_blob = rev1_mirrors
        .iter()
        .find(|(path, _)| path.as_str() == "detail.usda" || path.ends_with("/detail.usda"))
        .map(|(_, blob_id)| blob_id.clone())
        .context("missing detail.usda mirror entry")?;
    let assembly_blob = rev1_mirrors
        .iter()
        .find(|(path, _)| path.as_str() == "assembly.usda" || path.ends_with("/assembly.usda"))
        .map(|(_, blob_id)| blob_id.clone())
        .context("missing assembly.usda mirror entry")?;
    let scene_blob = rev1_mirrors
        .iter()
        .find(|(path, _)| {
            path.as_str() != "detail.usda"
                && !path.ends_with("/detail.usda")
                && path.as_str() != "assembly.usda"
                && !path.ends_with("/assembly.usda")
        })
        .map(|(_, blob_id)| blob_id.clone())
        .context("missing root scene mirror entry")?;

    fs::remove_file(shared_blob_path(&fixture.root, &detail_blob))?;
    write_file_atomic(
        &shared_blob_path(&fixture.root, &assembly_blob),
        b"corrupted optional mirror payload",
    )?;

    assert!(
        revision_store
            .load_verified_revision(&rev1_identity)?
            .is_some(),
        "missing or corrupt optional mirror blobs must not invalidate base revision"
    );
    let listed = revision_store.list_revisions()?;
    assert!(
        listed.iter().any(|record| record.revision_key == rev1_key),
        "list_revisions must succeed and retain valid base revision"
    );

    let gc_report = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_report.aborted_reason.is_none(),
        "GC must succeed when optional mirror payloads are missing or corrupt: {:?}",
        gc_report.aborted_reason
    );
    assert!(
        shared_store.contains(&scene_blob)?,
        "intact optional mirror blob must remain protected as a GC root"
    );

    fixture.write_detail_layer(8.0, "rev2")?;
    let (rev2_desc, _rev2_mirrors) = warm_scene_ready(&fixture)?;
    let rev2_key = rev2_desc
        .revision_identity
        .context("missing rev2 revision identity")?
        .to_hex();
    assert!(rev2_desc.generation > rev1_desc.generation);

    let listed_after_rev2 = revision_store.list_revisions()?;
    assert!(
        listed_after_rev2
            .iter()
            .any(|record| record.revision_key == rev1_key)
            && listed_after_rev2
                .iter()
                .any(|record| record.revision_key == rev2_key),
        "both historical rev1 and current rev2 must remain valid"
    );
    let gc_after_rev2 = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_after_rev2.aborted_reason.is_none(),
        "GC must succeed when historical revision has missing optional mirror payloads: {:?}",
        gc_after_rev2.aborted_reason
    );
    assert!(shared_store.contains(&scene_blob)?);

    // Re-warming rev1's exact source while an unrelated reader pin is active
    // must reuse the intact immutable base revision without quarantining it.
    fixture.write_detail_layer(0.0, "rev1")?;
    let config_hash = default_project_cache_config_hash();
    let store = fixture.cache_store();
    let _gen3 = store.advance_generation(fixture.scene_id, config_hash)?;
    let mut rewarm_descriptor = store
        .load_descriptor(fixture.scene_id)?
        .context("pending descriptor missing for rev1 re-warm")?;
    rewarm_descriptor.state = SceneCacheState::Ready;
    build_and_publish_managed_scene_cache_generation_with_delta(
        &fixture.root,
        &rewarm_descriptor,
        None,
        &eligible_all_layers_qualification(),
    )?
    .context("re-warming rev1 base revision must succeed with unrelated active pin")?;

    let rewarmed = store
        .load_descriptor(fixture.scene_id)?
        .context("published descriptor missing after rev1 re-warm")?;
    assert_eq!(rewarmed.state, SceneCacheState::Ready);
    assert_eq!(rewarmed.revision_identity, Some(rev1_digest));

    for entry in fs::read_dir(fixture.layout().cache_revisions_dir())? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with(".quarantine."),
            "valid base revision must not be quarantined: {name}"
        );
    }

    drop(unrelated_pin);
    Ok(())
}

#[test]
fn corrupt_retained_binary_mirrors_metadata_aborts_gc_conservatively_while_legacy_base_passes()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Retained Mirror Metadata GC", 0.0, "rev1")?;
    let (rev1_desc, _rev1_mirrors) = warm_scene_ready(&fixture)?;
    let rev1_key = rev1_desc
        .revision_identity
        .context("missing rev1 revision identity")?
        .to_hex();

    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let rev1_mirrors_path = revision_binary_mirrors_path(&revision_store, &rev1_key);
    let valid_bytes = fs::read(&rev1_mirrors_path)?;

    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let orphan_blob = shared_store.put(b"unreferenced orphan shared blob")?;

    // Corrupt JSON must abort GC conservatively.
    write_file_atomic(&rev1_mirrors_path, b"{not valid json")?;
    let gc_corrupt = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_corrupt.aborted_reason.is_some(),
        "GC must abort on corrupt retained binary-mirrors.json"
    );
    assert_eq!(gc_corrupt.removed_blobs, 0);
    assert_eq!(gc_corrupt.removed_revisions, 0);
    assert!(shared_store.contains(&orphan_blob)?);

    // Valid JSON with tampered blob_ids failing integrity must abort GC conservatively.
    let mut tampered: serde_json::Value = serde_json::from_slice(&valid_bytes)?;
    tampered["blob_ids"]
        .as_array_mut()
        .context("expected blob_ids array for retained binary-mirrors.json")?
        .push(serde_json::to_value(BlobId("a".repeat(64)))?);
    write_file_atomic(&rev1_mirrors_path, &serde_json::to_vec_pretty(&tampered)?)?;
    let gc_tampered = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_tampered.aborted_reason.is_some(),
        "GC must abort on retained binary-mirrors.json integrity mismatch"
    );
    assert_eq!(gc_tampered.removed_blobs, 0);
    assert_eq!(gc_tampered.removed_revisions, 0);
    assert!(shared_store.contains(&orphan_blob)?);

    // Missing integrity field must abort GC conservatively.
    let mut missing_integrity: serde_json::Value = serde_json::from_slice(&valid_bytes)?;
    missing_integrity
        .as_object_mut()
        .context("expected JSON object for retained binary-mirrors.json")?
        .remove("integrity");
    write_file_atomic(
        &rev1_mirrors_path,
        &serde_json::to_vec_pretty(&missing_integrity)?,
    )?;
    let gc_missing_integrity = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_missing_integrity.aborted_reason.is_some(),
        "GC must abort on retained binary-mirrors.json missing integrity"
    );
    assert_eq!(gc_missing_integrity.removed_blobs, 0);
    assert_eq!(gc_missing_integrity.removed_revisions, 0);
    assert!(shared_store.contains(&orphan_blob)?);

    // Removing the optional sidecar simulates a legacy base-only retained revision.
    fs::remove_file(&rev1_mirrors_path)?;
    assert!(
        revision_store
            .load_verified_revision_by_key(&rev1_key, None)?
            .is_some(),
        "base-only legacy retained revision must remain valid"
    );
    let gc_legacy = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_legacy.aborted_reason.is_none(),
        "GC must succeed for legacy base-only retained revision: {:?}",
        gc_legacy.aborted_reason
    );
    assert!(
        !shared_store.contains(&orphan_blob)?,
        "unreferenced orphan blob must be collected once metadata is absent"
    );
    assert!(gc_legacy.removed_blobs >= 1);
    Ok(())
}

fn blake3_file_digest(path: &Path) -> Result<[u8; 32]> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(*blake3::hash(&bytes).as_bytes())
}

fn store_base_only_revision(
    fixture: &ThreeLayerSceneFixture,
) -> Result<(
    RetainedRevisionRecord,
    SceneCacheDescriptorV3,
    SceneCacheIndex,
    SceneSpatialIndex,
)> {
    let config_hash = default_project_cache_config_hash();
    let live = usd_bevy::LiveStage::open_document(&fixture.scene_path)?;
    let identity = scene_revision_identity_from_snapshot(
        &fixture.root,
        fixture.scene_id,
        viewport_protocol::RuntimeProfile::NativeMedium,
        config_hash,
        &live,
    )?;
    let (index, spatial) =
        build_scene_cache_index_from_snapshot(&fixture.root, fixture.scene_id, 1, &live)?;
    let payload_bytes = index
        .entries
        .iter()
        .map(|entry| {
            entry.geometry.as_ref().map_or(0, |blob| blob.byte_size)
                + entry.material.as_ref().map_or(0, |blob| blob.byte_size)
                + entry.animation.as_ref().map_or(0, |blob| blob.byte_size)
        })
        .sum();
    let mut descriptor = SceneCacheDescriptorV3::invalidated(fixture.scene_id, 1, config_hash);
    descriptor.state = SceneCacheState::Ready;
    descriptor.source_content_hash = Some(identity.source_closure_digest);
    descriptor.revision_identity = Some(identity.digest());
    descriptor.prim_count = index.entries.len() as u64;
    descriptor.cacheable_count =
        index.entries.iter().filter(|entry| entry.cacheable).count() as u64;
    descriptor.estimated_cpu_bytes = payload_bytes;
    descriptor.estimated_gpu_bytes = payload_bytes;

    let scene_objects = fixture.cache_store().object_store(fixture.scene_id)?;
    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let attachment = revision_store.store_verified_revision_for_build_with_mirrors(
        &identity,
        &descriptor,
        &index,
        &spatial,
        &scene_objects,
        &[],
        &[],
        None,
    )?;
    assert_eq!(attachment, OptionalMirrorRootAttachment::NotRequested);
    let record = revision_store
        .load_verified_revision(&identity)?
        .context("base-only retained revision missing after store")?
        .record;
    Ok((record, descriptor, index, spatial))
}

fn snapshot_base_revision_digests(revision_dir: &Path) -> Result<([u8; 32], [u8; 32], [u8; 32])> {
    Ok((
        blake3_file_digest(&revision_dir.join("record.json"))?,
        blake3_file_digest(&revision_dir.join("index.bin"))?,
        blake3_file_digest(&revision_dir.join("spatial.bin"))?,
    ))
}

#[test]
fn base_only_retained_revision_gains_mirror_roots_without_rewriting_base_and_survives_zero_extra_gc()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Base Only Mirror Attachment", 0.0, "rev1")?;
    let (base_record, _, _, _) = store_base_only_revision(&fixture)?;
    let rev1_key = base_record.revision_key.clone();
    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let rev1_dir = revision_store.revision_dir(&rev1_key);
    let primary_mirrors_path = revision_binary_mirrors_path(&revision_store, &rev1_key);
    assert!(
        !primary_mirrors_path.exists(),
        "base-only revision must start without binary-mirrors.json"
    );
    let base_digests_before = snapshot_base_revision_digests(&rev1_dir)?;

    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let unrelated_blob = shared_store.put(b"unrelated active reader lease payload")?;
    let unrelated_pin = CachePinGuard::acquire(&fixture.root, Vec::new(), vec![unrelated_blob])?;

    let (rev1_desc, rev1_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(
        rev1_desc.revision_identity.map(|digest| digest.to_hex()),
        Some(rev1_key.clone())
    );
    assert_eq!(
        snapshot_base_revision_digests(&rev1_dir)?,
        base_digests_before,
        "attaching mirror roots must not rewrite record.json, index.bin, or spatial.bin"
    );
    for entry in fs::read_dir(fixture.layout().cache_revisions_dir())? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with(".quarantine."),
            "valid base revision must not be quarantined: {name}"
        );
    }

    let expected_rev1_blobs: std::collections::BTreeSet<BlobId> =
        rev1_mirrors.values().cloned().collect();
    assert_eq!(expected_rev1_blobs.len(), 3);
    assert!(
        primary_mirrors_path.is_file(),
        "primary binary-mirrors.json must be attached to existing base revision"
    );
    let attached_roots: std::collections::BTreeSet<BlobId> = revision_store
        .load_revision_binary_mirror_roots(&base_record)?
        .into_iter()
        .collect();
    assert_eq!(attached_roots, expected_rev1_blobs);

    let detail_rel = fixture.detail_relative_path();
    let rev1_detail_blob = rev1_mirrors[&detail_rel].clone();
    let rev1_detail_digest = *blake3::hash(&fs::read(&fixture.detail_path)?).as_bytes();
    let rev1_detail_key = HashDigest::new(layer_mirror_key(
        rev1_detail_digest,
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ));
    let rev1_detail_record_path = mirror_record_path(&fixture.layout(), rev1_detail_key);

    drop(unrelated_pin);
    // Hold only a revision-key pin (empty blob_ids) while advancing to rev2 and running GC.
    let revision_only_pin =
        CachePinGuard::acquire(&fixture.root, vec![rev1_key.clone()], Vec::new())?;

    fixture.write_detail_layer(9.0, "rev2")?;
    let (rev2_desc, rev2_mirrors) = warm_scene_ready(&fixture)?;
    assert!(rev2_desc.generation > rev1_desc.generation);
    assert_ne!(
        rev2_mirrors[&detail_rel], rev1_detail_blob,
        "rev2 detail mirror must differ from rev1 detail mirror"
    );

    let gc_report = collect_garbage(
        &fixture.root,
        GcPolicy {
            max_retained_revisions_per_target: 0,
            collect_orphaned_temps: true,
        },
    )?;
    assert!(
        gc_report.aborted_reason.is_none(),
        "GC must succeed cleanly: {:?}",
        gc_report.aborted_reason
    );
    assert!(
        shared_store.contains(&rev1_detail_blob)?,
        "rev1 unique detail mirror blob must survive zero-extra GC under revision-only pin"
    );
    assert!(
        rev1_detail_record_path.is_file(),
        "rev1 unique detail layer-mirror mapping must survive zero-extra GC under revision-only pin"
    );

    drop(revision_only_pin);
    Ok(())
}

#[test]
fn partial_retained_mirror_roots_expand_additively_without_rewriting_primary_or_base() -> Result<()>
{
    let fixture = ThreeLayerSceneFixture::create("Additive Mirror Supplements", 0.0, "rev1")?;
    let (base_record, descriptor, index, spatial) = store_base_only_revision(&fixture)?;
    let rev1_key = base_record.revision_key.clone();
    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let rev1_dir = revision_store.revision_dir(&rev1_key);
    let primary_mirrors_path = revision_binary_mirrors_path(&revision_store, &rev1_key);
    let scene_objects = fixture.cache_store().object_store(fixture.scene_id)?;
    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;

    let blob_1 = shared_store.put(b"mirror subset payload one")?;
    let blob_2 = shared_store.put(b"mirror subset payload two")?;
    let blob_3 = shared_store.put(b"mirror subset payload three")?;

    let initial = revision_store.store_verified_revision_for_build_with_mirrors(
        &base_record.identity,
        &descriptor,
        &index,
        &spatial,
        &scene_objects,
        &[],
        std::slice::from_ref(&blob_1),
        None,
    )?;
    assert_eq!(initial, OptionalMirrorRootAttachment::Attached);
    let base_digests_before = snapshot_base_revision_digests(&rev1_dir)?;
    let primary_bytes_before = fs::read(&primary_mirrors_path)?;

    let expanded = revision_store.store_verified_revision_for_build_with_mirrors(
        &base_record.identity,
        &descriptor,
        &index,
        &spatial,
        &scene_objects,
        &[],
        &[blob_1.clone(), blob_2.clone(), blob_3.clone()],
        None,
    )?;
    assert_eq!(expanded, OptionalMirrorRootAttachment::Attached);
    assert_eq!(
        snapshot_base_revision_digests(&rev1_dir)?,
        base_digests_before,
        "additive supplement must not rewrite base revision files"
    );
    assert_eq!(
        fs::read(&primary_mirrors_path)?,
        primary_bytes_before,
        "additive supplement must not rewrite primary binary-mirrors.json"
    );

    let mut supplements: Vec<String> = Vec::new();
    for entry in fs::read_dir(&rev1_dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("binary-mirrors-") && name.ends_with(".json") {
            supplements.push(name);
        }
    }
    assert_eq!(
        supplements.len(),
        1,
        "expected exactly one additive binary-mirrors-<hex>.json supplement"
    );

    let expected_union: std::collections::BTreeSet<BlobId> =
        [blob_1.clone(), blob_2.clone(), blob_3.clone()]
            .into_iter()
            .collect();
    let loaded_union: std::collections::BTreeSet<BlobId> = revision_store
        .load_revision_binary_mirror_roots(&base_record)?
        .into_iter()
        .collect();
    assert_eq!(loaded_union, expected_union);

    let repeated = revision_store.store_verified_revision_for_build_with_mirrors(
        &base_record.identity,
        &descriptor,
        &index,
        &spatial,
        &scene_objects,
        &[],
        &[blob_1, blob_2, blob_3],
        None,
    )?;
    assert_eq!(repeated, OptionalMirrorRootAttachment::AlreadyRooted);
    let mut supplements_after: Vec<String> = Vec::new();
    for entry in fs::read_dir(&rev1_dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("binary-mirrors-") && name.ends_with(".json") {
            supplements_after.push(name);
        }
    }
    assert_eq!(
        supplements_after, supplements,
        "repeated call must not create additional supplement files"
    );
    Ok(())
}

#[test]
fn optional_mirror_root_attachment_failure_still_publishes_valid_base_and_recovers_on_retry()
-> Result<()> {
    let fixture = ThreeLayerSceneFixture::create("Optional Mirror Failure Recovery", 0.0, "rev1")?;
    let (base_record, _, _, _) = store_base_only_revision(&fixture)?;
    let rev1_key = base_record.revision_key.clone();
    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let rev1_dir = revision_store.revision_dir(&rev1_key);
    let primary_mirrors_path = revision_binary_mirrors_path(&revision_store, &rev1_key);
    let base_digests_before = snapshot_base_revision_digests(&rev1_dir)?;

    // Plant an unexpected directory at the optional sidecar path while keeping base files valid.
    fs::create_dir(&primary_mirrors_path)?;

    let config_hash = default_project_cache_config_hash();
    let store = fixture.cache_store();
    let _gen1 = store.advance_generation(fixture.scene_id, config_hash)?;
    let mut gen1_desc = store
        .load_descriptor(fixture.scene_id)?
        .context("missing pending descriptor for blocked mirror run")?;
    gen1_desc.state = SceneCacheState::Ready;
    let built = build_and_publish_managed_scene_cache_generation_with_delta(
        &fixture.root,
        &gen1_desc,
        None,
        &eligible_all_layers_qualification(),
    )?;
    assert!(
        built.is_some(),
        "optional mirror attachment failure must not prevent valid base publication"
    );

    let published = store
        .load_descriptor(fixture.scene_id)?
        .context("published base descriptor missing")?;
    assert_eq!(published.state, SceneCacheState::Ready);
    assert_eq!(
        published.revision_identity.map(|digest| digest.to_hex()),
        Some(rev1_key.clone())
    );
    assert_eq!(
        snapshot_base_revision_digests(&rev1_dir)?,
        base_digests_before,
        "optional attachment failure must leave base revision files untouched"
    );

    let gc_blocked = collect_garbage(&fixture.root, GcPolicy::default())?;
    assert!(
        gc_blocked.aborted_reason.is_some(),
        "GC must abort conservatively on unexpected directory at binary-mirrors.json"
    );
    assert_eq!(gc_blocked.removed_blobs, 0);
    assert_eq!(gc_blocked.removed_revisions, 0);

    // Clear the blocker and re-warm; retained mirror roots must attach cleanly.
    fs::remove_dir(&primary_mirrors_path)?;
    let (retry_desc, retry_mirrors) = warm_scene_ready(&fixture)?;
    assert_eq!(retry_desc.state, SceneCacheState::Ready);
    assert_eq!(
        retry_desc.revision_identity.map(|digest| digest.to_hex()),
        Some(rev1_key)
    );
    assert!(
        primary_mirrors_path.is_file(),
        "retained binary-mirrors.json must attach cleanly on retry"
    );
    assert_eq!(
        snapshot_base_revision_digests(&rev1_dir)?,
        base_digests_before,
        "recovery retry must not rewrite base revision files"
    );
    let expected_blobs: std::collections::BTreeSet<BlobId> =
        retry_mirrors.values().cloned().collect();
    let attached_blobs: std::collections::BTreeSet<BlobId> = revision_store
        .load_revision_binary_mirror_roots(&base_record)?
        .into_iter()
        .collect();
    assert_eq!(attached_blobs, expected_blobs);
    Ok(())
}

#[test]
fn tamper_between_preverify_and_publish_is_detected_and_rejected() -> Result<()> {
    let fixture =
        ThreeLayerSceneFixture::create("Tamper Between Preverify And Publish", 0.0, "rev1")?;
    let (base_record, descriptor, index, spatial) = store_base_only_revision(&fixture)?;
    let revision_store = ImmutableRevisionStore::new(&fixture.root);
    let scene_objects = fixture.cache_store().object_store(fixture.scene_id)?;
    let shared_store = FilesystemBlobStore::new(fixture.layout().shared_cache_objects_dir())?;
    let primary_mirrors_path =
        revision_binary_mirrors_path(&revision_store, &base_record.revision_key);

    // Case 1: Length-changing tamper after pre-verification triggers metadata drift
    // and streaming verification fallback, rejecting mirror attachment.
    let payload_len_tamper = b"binary-mirror-payload-before-length-tamper";
    let blob_len_tamper = shared_store.put(payload_len_tamper)?;
    let preverified_len =
        revision_store.preverify_binary_mirror_blobs(std::slice::from_ref(&blob_len_tamper))?;
    let blob_len_path = fixture
        .layout()
        .shared_cache_objects_dir()
        .join(&blob_len_tamper.0[..2])
        .join(format!("{}.blob", blob_len_tamper.0));
    fs::write(&blob_len_path, b"short-tamper")?;

    let outcome_len = revision_store.store_verified_revision_for_build_with_mirrors(
        &base_record.identity,
        &descriptor,
        &index,
        &spatial,
        &scene_objects,
        &[],
        std::slice::from_ref(&blob_len_tamper),
        Some(&preverified_len),
    )?;
    assert!(
        matches!(outcome_len, OptionalMirrorRootAttachment::Unavailable(ref reason) if reason.contains("digest mismatch")),
        "length-tampered blob must fail locked revalidation: {outcome_len:?}"
    );
    assert!(!primary_mirrors_path.exists());

    // Case 2: Same-length flipped-byte tamper with bumped mtime triggers metadata
    // drift and streaming digest check.
    let payload_flip = b"binary-mirror-payload-before-byte-flip-test";
    let blob_flip = shared_store.put(payload_flip)?;
    let preverified_flip =
        revision_store.preverify_binary_mirror_blobs(std::slice::from_ref(&blob_flip))?;
    let blob_flip_path = fixture
        .layout()
        .shared_cache_objects_dir()
        .join(&blob_flip.0[..2])
        .join(format!("{}.blob", blob_flip.0));
    let mut flipped = payload_flip.to_vec();
    flipped[0] ^= 0xFF;
    fs::write(&blob_flip_path, &flipped)?;
    let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    fs::OpenOptions::new()
        .write(true)
        .open(&blob_flip_path)?
        .set_modified(bumped)?;

    let outcome_flip = revision_store.store_verified_revision_for_build_with_mirrors(
        &base_record.identity,
        &descriptor,
        &index,
        &spatial,
        &scene_objects,
        &[],
        std::slice::from_ref(&blob_flip),
        Some(&preverified_flip),
    )?;
    assert!(
        matches!(outcome_flip, OptionalMirrorRootAttachment::Unavailable(ref reason) if reason.contains("digest mismatch")),
        "byte-flipped blob must fail locked revalidation: {outcome_flip:?}"
    );
    assert!(!primary_mirrors_path.exists());

    // Case 3: Deleting blob between outside-lock pre-verify and `before_publish`
    // in the full build pipeline rejects mirror roots while keeping base Ready.
    struct TamperMirrorBlobsBeforePublish;
    impl super::GenerationPublishObserver for TamperMirrorBlobsBeforePublish {
        fn before_publish(&self, project_root: &Path) {
            let layout = ProjectStorageLayout::new(project_root);
            let shared_dir = layout.shared_cache_objects_dir();
            if let Ok(shards) = fs::read_dir(&shared_dir) {
                for shard in shards.flatten() {
                    if shard.path().is_dir()
                        && let Ok(files) = fs::read_dir(shard.path())
                    {
                        for file in files.flatten() {
                            if file.path().extension().is_some_and(|ext| ext == "blob") {
                                let _ =
                                    fs::write(file.path(), b"tampered-between-preverify-and-lock");
                            }
                        }
                    }
                }
            }
        }
    }

    let fixture_pipeline = ThreeLayerSceneFixture::create("Pipeline Tamper", 0.0, "rev1")?;
    let config_hash = default_project_cache_config_hash();
    let store = fixture_pipeline.cache_store();
    let _gen = store.advance_generation(fixture_pipeline.scene_id, config_hash)?;
    let mut pending = store
        .load_descriptor(fixture_pipeline.scene_id)?
        .context("missing pending descriptor")?;
    pending.state = SceneCacheState::Ready;

    let built = super::build_and_publish_scene_cache_generation_inner(
        &fixture_pipeline.root,
        &pending,
        true,
        None,
        &eligible_all_layers_qualification(),
        &TamperMirrorBlobsBeforePublish,
    )?;
    assert!(
        built.is_some(),
        "base scene cache must still publish Ready when optional mirrors are tampered before lock"
    );
    let published = store
        .load_descriptor(fixture_pipeline.scene_id)?
        .context("missing published descriptor")?;
    assert_eq!(published.state, SceneCacheState::Ready);
    let rev_key = published
        .revision_identity
        .context("missing revision identity")?
        .to_hex();
    let pipeline_rev_store = ImmutableRevisionStore::new(&fixture_pipeline.root);
    let verified = pipeline_rev_store
        .load_verified_revision_by_key(&rev_key, None)?
        .context("verified base revision must remain readable")?;
    assert!(
        pipeline_rev_store
            .load_revision_binary_mirror_roots(&verified.record)?
            .is_empty(),
        "tampered binary mirror blobs must not be rooted on the retained revision"
    );
    Ok(())
}
