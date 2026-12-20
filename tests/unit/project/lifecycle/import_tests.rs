use std::{collections::BTreeMap, fs, path::Path};

use tempfile::tempdir;
use usd_project::{ProjectManifestV1, ProjectRoot};

use super::*;
use crate::project::catalog::{
    manifest_store::ManifestStore, workspace_registry::WorkspaceRegistry,
};

#[test]
fn opening_the_workspace_leaves_legacy_root_migration_to_activation() {
    let directory = tempdir().unwrap();
    let project_root = directory.path().join("legacy");
    usd_git::Repository::init(&project_root).unwrap();
    let project_id = usd_project::ProjectId::new_v4();
    let manifest = ProjectManifestV1::new(
        project_id,
        "Legacy Project",
        ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(&project_root, &manifest).unwrap();

    let registry_path = directory.path().join("workspace.json");
    let mut registry = WorkspaceRegistry::load(&registry_path).unwrap();
    registry.register(project_id, &project_root, None).unwrap();

    let service = ProjectApplicationService::open(&registry_path).unwrap();
    assert_eq!(
        ManifestStore::read_validated(&project_root)
            .unwrap()
            .raw()
            .root,
        ProjectRoot::Empty
    );

    service.prepare_project_root_for_activation(project_id);
    let migrated = ManifestStore::read_validated(&project_root).unwrap();
    let ProjectRoot::Scene(root_scene_id) = migrated.raw().root else {
        panic!("legacy Project must migrate to a protected Root Scene");
    };
    assert!(
        crate::project::scene::root::is_protected_root_scene(
            &crate::project::scene::authoring::scene_path(&project_root, root_scene_id),
            root_scene_id,
        )
        .unwrap()
    );
}

#[test]
fn rejected_native_import_authorization_precedes_legacy_manifest_migration() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("native-legacy");
    usd_git::Repository::init(&root).unwrap();
    let manifest = ProjectManifestV1::new(
        usd_project::ProjectId::new_v4(),
        "Native Legacy",
        ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    fs::create_dir_all(root.join(".usdhub")).unwrap();
    fs::write(
        root.join(".usdhub/project.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let registry_path = directory.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).unwrap();
    let inspection = service.inspect_project(&root).unwrap();
    assert_eq!(
        inspection.classification,
        project_protocol::ProjectInspectionClassification::NativeUsdHub
    );
    assert!(!root.join("project.json").exists());
    let before = snapshot(&root);
    let registry_before = fs::read(&registry_path).ok();
    let mut called = false;
    let error = service
        .import_project_guarded(&root, &inspection, |target| {
            called = true;
            assert_eq!(target, root);
            Err(ProjectWriteError::ConcurrentChange)
        })
        .unwrap_err();
    assert!(called);
    assert!(matches!(error, ProjectWriteError::ConcurrentChange));
    assert_eq!(snapshot(&root), before);
    assert!(root.join(".usdhub/project.json").is_file());
    assert!(!root.join("project.json").exists());
    assert_eq!(fs::read(&registry_path).ok(), registry_before);
}

#[test]
fn rejected_final_import_authorization_preserves_repository_and_registry() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("adoptable");
    usd_git::Repository::init(&root).unwrap();
    let registry_path = directory.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).unwrap();
    let inspection = service.inspect_project(&root).unwrap();
    let before = snapshot(&root);
    let registry_before = fs::read(&registry_path).ok();
    let error = service
        .import_project_guarded(&root, &inspection, |target| {
            assert_eq!(target, root);
            Err(ProjectWriteError::ConcurrentChange)
        })
        .unwrap_err();
    assert!(matches!(error, ProjectWriteError::ConcurrentChange));
    assert_eq!(snapshot(&root), before);
    assert_eq!(fs::read(&registry_path).ok(), registry_before);
}

#[test]
fn tracked_derived_state_changes_invalidate_an_old_import_inspection() {
    let directory = tempdir().unwrap();
    let project_root = directory.path().join("stale-tracked-derived");
    usd_git::Repository::init(&project_root).unwrap();
    let service = ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let inspection = service.inspect_project(&project_root).unwrap();

    fs::create_dir_all(project_root.join(".usdhub/cache")).unwrap();
    fs::write(project_root.join(".usdhub/cache/object"), b"cache").unwrap();
    run_git(&project_root, ["add", "."]);
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();

    assert!(matches!(
        service.import_project(&project_root, &inspection),
        Err(ProjectWriteError::ConcurrentChange)
    ));
}

pub(super) fn run_git<const N: usize>(root: &Path, args: [&str; N]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(super) fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn visit(root: &Path, current: &Path, output: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries = fs::read_dir(current)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if path.is_dir() {
                visit(root, &path, output);
            } else {
                output.insert(relative, fs::read(path).unwrap());
            }
        }
    }

    let mut output = BTreeMap::new();
    visit(root, root, &mut output);
    output
}
