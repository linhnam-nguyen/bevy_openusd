use super::*;
use crate::project::models::import::ModelImportRequest;

#[test]
fn preflight_rejection_and_rollback_preserve_canonical_preimage() -> Result<()> {
    let project = tempfile::tempdir()?;
    let original = project.path().join("asset.usda");
    fs::write(
        &original,
        "#usda 1.0\n( defaultPrim = \"Asset\" )\ndef Xform \"Asset\" (kind = \"component\") {}\n",
    )?;
    let manifest = ProjectManifestV1::new(
        usd_project::ProjectId::new_v4(),
        "Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &manifest)?;
    let manifest_path = crate::project::catalog::manifest_store::manifest_path(project.path());
    let preimage = fs::read(&manifest_path)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original.clone(),
        inspection,
    })?;
    let request = || ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &manifest,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    };
    // Force source validation failure without canonical mutation.
    let moved = project.path().join("moved.usda");
    fs::rename(&original, &moved)?;
    let rejected = publish_model_wrapper_with_provenance(request(), None).unwrap_err();
    assert_eq!(rejected.outcome, TransactionFailure::RejectedBeforeMutation);
    assert_eq!(fs::read(&manifest_path)?, preimage);
    fs::rename(&moved, &original)?;
    // A nonempty destination prevents the canonical source-directory rename.
    let layout = ProjectStorageLayout::new(project.path());
    let blocked = layout.canonical_model_import_dir(prepared.id);
    fs::create_dir_all(&blocked)?;
    fs::write(blocked.join("preexisting"), b"preserve")?;
    let rolled_back = publish_model_wrapper_with_provenance(request(), None).unwrap_err();
    assert_eq!(rolled_back.outcome, TransactionFailure::RolledBack);
    assert_eq!(fs::read(&manifest_path)?, preimage);
    assert_eq!(fs::read(blocked.join("preexisting"))?, b"preserve");
    assert!(!layout.canonical_models_dir().join("asset").exists());
    Ok(())
}

#[test]
fn published_model_with_deferred_cleanup_preserves_canonical_state_and_residue() -> Result<()> {
    let project = tempfile::tempdir()?;
    let original = project.path().join("asset.usda");
    fs::write(
        &original,
        "#usda 1.0\n( defaultPrim = \"Asset\" )\ndef Xform \"Asset\" (kind = \"component\") {}\n",
    )?;
    let manifest = ProjectManifestV1::new(
        usd_project::ProjectId::new_v4(),
        "Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &manifest)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original,
        inspection,
    })?;
    let mut retained_tx_dir = None;
    let outcome = publish_model_wrapper_with_cleanup(
        ModelWrapperRequest {
            project_root: project.path(),
            base_manifest: &manifest,
            prepared: &prepared,
            set_as_root: true,
            placement: None,
        },
        None,
        |tx_dir| {
            retained_tx_dir = Some(tx_dir.to_path_buf());
            Err(anyhow::anyhow!("injected cleanup failure"))
        },
    )
    .map_err(|failure| failure.error)?;
    assert_eq!(outcome.cleanup, TransactionCleanup::Pending);
    assert!(
        outcome
            .published
            .manifest
            .models
            .iter()
            .any(|entry| entry.id == prepared.id)
    );
    assert!(model_wrapper_path(project.path(), outcome.published.id).is_file());
    let manifest_path = crate::project::catalog::manifest_store::manifest_path(project.path());
    let written: ProjectManifestV1 = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    assert!(written.models.iter().any(|entry| entry.id == prepared.id));
    let tx_dir = retained_tx_dir.expect("cleanup closure receives transaction directory");
    assert!(tx_dir.exists());
    assert!(
        project
            .path()
            .join(PROJECT_METADATA_DIRECTORY)
            .join(TRANSACTIONS_DIRECTORY)
            .exists()
    );
    Ok(())
}
