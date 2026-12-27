use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use usd_project::{
    ProjectId, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, StorageKey,
};

use super::{
    ClosurePublishError, publish_closure_and_manifest_atomic,
    publish_closure_and_manifest_atomic_with_hook,
};
use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::wrapper::closure_directory_fingerprint;

struct ClosurePublishFixture {
    _tempdir: TempDir,
    project_root: PathBuf,
    ours_dir: PathBuf,
    staged_dir: PathBuf,
    tx_dir: PathBuf,
    manifest_initial: ProjectManifestV1,
    manifest_candidate: ProjectManifestV1,
    manifest_external: ProjectManifestV1,
    ours_fingerprint: String,
    manifest_fingerprint: String,
}

impl ClosurePublishFixture {
    fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("create tempdir");
        let project_root = tempdir.path().join("project");
        let ours_dir = project_root.join("imports").join("models").join("model-1");
        let tx_dir = project_root
            .join(".usdhub")
            .join(".transactions")
            .join("tx");
        let staged_dir = tx_dir.join("staged");
        fs::create_dir_all(&ours_dir).expect("create ours_dir");
        fs::create_dir_all(&staged_dir).expect("create staged_dir");

        fs::write(ours_dir.join("model.usda"), b"#usda 1.0\n# ours original\n")
            .expect("write original closure layer");
        fs::write(
            staged_dir.join("model.usda"),
            b"#usda 1.0\n# staged update\n",
        )
        .expect("write staged closure layer");

        let project_id = ProjectId::new_v4();
        let scene_id = SceneId::new_v4();
        let make_manifest = |name: &str| {
            ProjectManifestV1::new(
                project_id,
                name,
                ProjectRoot::Scene(scene_id),
                vec![SceneManifestEntry {
                    id: scene_id,
                    storage_key: StorageKey::new("root-scene").expect("valid storage key"),
                    display_name: "Root Scene".to_owned(),
                }],
                Vec::new(),
            )
        };
        let manifest_initial = make_manifest("Initial Project");
        let manifest_candidate = make_manifest("Candidate Project");
        let manifest_external = make_manifest("External Concurrent Project");

        ManifestStore::write_manifest_atomic(&project_root, &manifest_initial)
            .expect("write initial manifest");
        let manifest_bytes =
            fs::read(manifest_path(&project_root)).expect("read initial manifest bytes");
        let manifest_fingerprint = blake3::hash(&manifest_bytes).to_hex().to_string();
        let ours_fingerprint =
            closure_directory_fingerprint(&ours_dir).expect("fingerprint initial closure");

        Self {
            _tempdir: tempdir,
            project_root,
            ours_dir,
            staged_dir,
            tx_dir,
            manifest_initial,
            manifest_candidate,
            manifest_external,
            ours_fingerprint,
            manifest_fingerprint,
        }
    }

    fn write_external_manifest(&self) -> Vec<u8> {
        ManifestStore::write_manifest_atomic(&self.project_root, &self.manifest_external)
            .expect("write external manifest");
        fs::read(manifest_path(&self.project_root)).expect("read external manifest bytes")
    }

    fn read_ours_layer(&self) -> Vec<u8> {
        fs::read(self.ours_dir.join("model.usda")).expect("read canonical closure layer")
    }

    fn read_manifest_bytes(&self) -> Vec<u8> {
        fs::read(manifest_path(&self.project_root)).expect("read manifest bytes")
    }
}

fn manifest_name(project_root: &Path) -> String {
    ManifestStore::read_validated(project_root)
        .expect("read validated manifest")
        .raw()
        .name
        .clone()
}

#[test]
fn publish_closure_and_manifest_succeeds_when_preimages_match() {
    let fixture = ClosurePublishFixture::new();

    publish_closure_and_manifest_atomic(
        &fixture.project_root,
        &fixture.ours_dir,
        &fixture.staged_dir,
        &fixture.tx_dir,
        &fixture.manifest_candidate,
        true,
        &fixture.ours_fingerprint,
        &fixture.manifest_fingerprint,
        "Model update",
    )
    .expect("matching preimages must publish cleanly");

    assert_eq!(fixture.read_ours_layer(), b"#usda 1.0\n# staged update\n");
    assert_eq!(manifest_name(&fixture.project_root), "Candidate Project");
    assert_ne!(
        fixture.manifest_initial.name,
        manifest_name(&fixture.project_root)
    );
}

#[test]
fn preflight_external_manifest_edit_rejects_without_touching_closure_or_manifest() {
    let fixture = ClosurePublishFixture::new();
    let external_manifest_bytes = fixture.write_external_manifest();

    let error = publish_closure_and_manifest_atomic(
        &fixture.project_root,
        &fixture.ours_dir,
        &fixture.staged_dir,
        &fixture.tx_dir,
        &fixture.manifest_candidate,
        true,
        &fixture.ours_fingerprint,
        &fixture.manifest_fingerprint,
        "Model update",
    )
    .expect_err("external manifest edit must trigger pre-flight conflict");

    assert!(
        matches!(error, ClosurePublishError::PreimageConflict(_)),
        "expected PreimageConflict, got {error:?}"
    );
    assert_eq!(fixture.read_ours_layer(), b"#usda 1.0\n# ours original\n");
    assert_eq!(fixture.read_manifest_bytes(), external_manifest_bytes);
}

#[test]
fn external_closure_edit_rejects_without_modifying_manifest_or_closure() {
    let fixture = ClosurePublishFixture::new();
    let initial_manifest_bytes = fixture.read_manifest_bytes();
    let external_closure_bytes = b"#usda 1.0\n# external closure edit\n";
    fs::write(fixture.ours_dir.join("model.usda"), external_closure_bytes)
        .expect("apply external closure edit");

    let error = publish_closure_and_manifest_atomic(
        &fixture.project_root,
        &fixture.ours_dir,
        &fixture.staged_dir,
        &fixture.tx_dir,
        &fixture.manifest_candidate,
        true,
        &fixture.ours_fingerprint,
        &fixture.manifest_fingerprint,
        "Model update",
    )
    .expect_err("external closure edit must trigger conflict before swap");

    assert!(
        matches!(error, ClosurePublishError::PreimageConflict(_)),
        "expected PreimageConflict, got {error:?}"
    );
    assert_eq!(fixture.read_ours_layer(), external_closure_bytes);
    assert_eq!(fixture.read_manifest_bytes(), initial_manifest_bytes);
}

#[test]
fn post_swap_external_manifest_edit_rolls_back_closure_and_preserves_external_manifest() {
    let fixture = ClosurePublishFixture::new();
    let mut external_manifest_bytes = Vec::new();

    let error = publish_closure_and_manifest_atomic_with_hook(
        &fixture.project_root,
        &fixture.ours_dir,
        &fixture.staged_dir,
        &fixture.tx_dir,
        &fixture.manifest_candidate,
        true,
        &fixture.ours_fingerprint,
        &fixture.manifest_fingerprint,
        "Model update",
        || {
            external_manifest_bytes = fixture.write_external_manifest();
        },
    )
    .expect_err("post-swap external manifest edit must reject manifest rename");

    assert!(
        matches!(error, ClosurePublishError::PreimageConflict(_)),
        "expected PreimageConflict, got {error:?}"
    );
    assert_eq!(
        fixture.read_ours_layer(),
        b"#usda 1.0\n# ours original\n",
        "post-swap conflict must roll back closure directory to original bytes"
    );
    assert_eq!(
        fixture.read_manifest_bytes(),
        external_manifest_bytes,
        "post-swap rollback must preserve externally modified project.json verbatim"
    );
}
