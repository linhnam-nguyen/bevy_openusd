use super::*;
use crate::project::service::test_support::service_with_project;
use crate::project::storage::ProjectStorageLayout;

#[test]
fn preparation_context_does_not_migrate_a_legacy_only_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let (service, project) = service_with_project(directory.path());
    let entry = service.registry.get(project.id).unwrap();
    let layout = ProjectStorageLayout::new(entry.repository_locator());
    let canonical = layout.canonical_manifest_path();
    let legacy = layout.legacy_manifest_path();
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::rename(&canonical, &legacy).unwrap();
    let original = std::fs::read(&legacy).unwrap();
    let binding = ModelPreparationBinding {
        source: project_protocol::LocalSelectionToken::new("source"),
        operation_id: "read-only".into(),
        generation: 1,
        project_id: project.id,
        target: ProjectWriteTarget::Project(project.id),
    };
    assert!(matches!(
        capture_context(&service, &binding),
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable
        })
    ));
    assert!(!canonical.exists());
    assert_eq!(std::fs::read(legacy).unwrap(), original);
}

#[test]
fn reconciliation_reports_definitive_rollback_and_incomplete_attempts_repeatedly() {
    let directory = tempfile::tempdir().unwrap();
    let (service, project) = service_with_project(directory.path());
    let binding = ModelPreparationBinding {
        source: project_protocol::LocalSelectionToken::new("receipt"),
        operation_id: "recovery".into(),
        generation: 1,
        project_id: project.id,
        target: ProjectWriteTarget::Project(project.id),
    };
    let context = capture_context(&service, &binding).unwrap();
    let queue = ProjectModelPreparationQueue::default();
    let model_id = usd_project::ModelId::new_v4();
    queue
        .begin_publication(&binding, context.clone(), model_id)
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            reconcile_model_publication(&service, &queue, &binding).unwrap(),
            ModelPublicationReconciliation::Indeterminate { model_id }
        );
    }
    queue.mark_failed(&binding, TransactionFailure::RolledBack);
    for _ in 0..2 {
        assert_eq!(
            reconcile_model_publication(&service, &queue, &binding).unwrap(),
            ModelPublicationReconciliation::RolledBack { model_id }
        );
    }
    queue.acknowledge_publication(&binding).unwrap();
    queue.acknowledge_publication(&binding).unwrap();
    queue
        .begin_publication(&binding, context, model_id)
        .unwrap();
    queue.mark_failed(&binding, TransactionFailure::RollbackIncomplete);
    assert_eq!(
        reconcile_model_publication(&service, &queue, &binding).unwrap(),
        ModelPublicationReconciliation::RollbackIncomplete { model_id }
    );
    assert!(queue.acknowledge_publication(&binding).is_err());
}

#[test]
fn workspace_writes_remain_blocked_until_definitive_receipt_acknowledgement() {
    let directory = tempfile::tempdir().unwrap();
    let (service, project) = service_with_project(directory.path());
    let binding = ModelPreparationBinding {
        source: project_protocol::LocalSelectionToken::new("admission"),
        operation_id: "admission".into(),
        generation: 1,
        project_id: project.id,
        target: ProjectWriteTarget::Project(project.id),
    };
    let context = capture_context(&service, &binding).unwrap();
    let queue = ProjectModelPreparationQueue::default();
    assert!(!queue.recovery_pending().unwrap());
    assert!(queue.ensure_write_admission().is_ok());
    queue
        .begin_publication(&binding, context.clone(), usd_project::ModelId::new_v4())
        .unwrap();
    assert!(queue.recovery_pending().unwrap());
    assert!(matches!(
        queue.ensure_write_admission(),
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::Busy
        })
    ));
    let other_id = usd_project::ProjectId::new_v4();
    let other = ModelPreparationBinding {
        source: project_protocol::LocalSelectionToken::new("other"),
        operation_id: "other".into(),
        generation: 1,
        project_id: other_id,
        target: ProjectWriteTarget::Project(other_id),
    };
    assert!(
        queue
            .begin_publication(&other, context.clone(), usd_project::ModelId::new_v4())
            .is_err()
    );
    assert!(queue.acknowledge_publication(&binding).is_err());
    queue.mark_failed(&binding, TransactionFailure::RolledBack);
    assert!(queue.ensure_write_admission().is_err());
    queue.acknowledge_publication(&binding).unwrap();
    assert!(queue.ensure_write_admission().is_ok());
    queue
        .begin_publication(&binding, context, usd_project::ModelId::new_v4())
        .unwrap();
    queue.mark_failed(&binding, TransactionFailure::RollbackIncomplete);
    assert!(queue.acknowledge_publication(&binding).is_err());
    assert!(queue.ensure_write_admission().is_err());
}

#[test]
fn recovery_read_routes_do_not_migrate_legacy_only_manifest() {
    use project_protocol::{
        ProjectListItem, ProjectReadCommand, ProjectReadRequest, ProjectReadResponse,
    };
    let directory = tempfile::tempdir().unwrap();
    let (service, project) = service_with_project(directory.path());
    let entry = service.registry.get(project.id).unwrap();
    let layout = ProjectStorageLayout::new(entry.repository_locator());
    let canonical = layout.canonical_manifest_path();
    let legacy = layout.legacy_manifest_path();
    // First qualify that the read-only route still works for canonical data.
    assert!(
        service
            .execute_canonical_read(ProjectReadCommand::new(ProjectReadRequest::GetProjectTree(
                project.id
            )))
            .result
            .is_ok()
    );
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::rename(&canonical, &legacy).unwrap();
    let original = std::fs::read(&legacy).unwrap();
    let reply =
        service.execute_canonical_read(ProjectReadCommand::new(ProjectReadRequest::ListProjects));
    let Ok(ProjectReadResponse::Projects(items)) = reply.result else {
        panic!("expected catalogue");
    };
    assert!(items.iter().any(|item| matches!(item, ProjectListItem::Unavailable { project_id, .. } if *project_id == project.id)));
    for request in [
        ProjectReadRequest::GetProjectTree(project.id),
        ProjectReadRequest::GetProjectRepositorySummary(project.id),
    ] {
        assert!(
            service
                .execute_canonical_read(ProjectReadCommand::new(request))
                .result
                .is_err()
        );
    }
    assert!(!canonical.exists());
    assert_eq!(std::fs::read(legacy).unwrap(), original);
}

#[test]
fn recovery_read_routes_preserve_pending_transaction_evidence() {
    use project_protocol::{
        ProjectListItem, ProjectReadCommand, ProjectReadRequest, ProjectReadResponse,
    };
    let directory = tempfile::tempdir().unwrap();
    let (service, project) = service_with_project(directory.path());
    let root = service
        .registry
        .get(project.id)
        .unwrap()
        .repository_locator();
    let manifest = ProjectStorageLayout::new(root).canonical_manifest_path();
    let before = std::fs::read(&manifest).unwrap();
    let evidence = root.join(".usdhub/.transactions/model-recovery/manifest-preimage.json");
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    std::fs::write(&evidence, b"retained transaction evidence").unwrap();
    let reply =
        service.execute_canonical_read(ProjectReadCommand::new(ProjectReadRequest::ListProjects));
    let Ok(ProjectReadResponse::Projects(items)) = reply.result else {
        panic!("expected catalogue");
    };
    assert!(items.iter().any(|item| matches!(item, ProjectListItem::Unavailable { project_id, .. } if *project_id == project.id)));
    for request in [
        ProjectReadRequest::GetProjectTree(project.id),
        ProjectReadRequest::GetProjectRepositorySummary(project.id),
    ] {
        assert!(
            service
                .execute_canonical_read(ProjectReadCommand::new(request))
                .result
                .is_err()
        );
    }
    assert_eq!(
        std::fs::read(&evidence).unwrap(),
        b"retained transaction evidence"
    );
    assert_eq!(std::fs::read(&manifest).unwrap(), before);
}

#[test]
fn reconciliation_reports_published_cleanup_pending_and_blocks_acknowledgement() {
    let directory = tempfile::tempdir().unwrap();
    let (service, project) = service_with_project(directory.path());
    let root = service
        .registry
        .get(project.id)
        .unwrap()
        .repository_locator();
    let evidence = root.join(".usdhub/.transactions/model-cleanup/manifest-preimage.json");
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    std::fs::write(&evidence, b"retained cleanup residue").unwrap();
    let binding = ModelPreparationBinding {
        source: project_protocol::LocalSelectionToken::new("cleanup-pending"),
        operation_id: "cleanup-pending".into(),
        generation: 1,
        project_id: project.id,
        target: ProjectWriteTarget::Project(project.id),
    };
    let context = capture_context(&service, &binding).ok();
    let queue = ProjectModelPreparationQueue::default();
    let model_id = usd_project::ModelId::new_v4();
    let context = context.unwrap_or_else(|| PreparationContext {
        parent_scene: usd_project::SceneId::new_v4(),
        branch: Some("main".into()),
        head: None,
    });
    queue
        .begin_publication(&binding, context.clone(), model_id)
        .unwrap();
    queue.mark_published(&binding, None, false, false);
    queue.mark_stage_handoff_submitted(&binding, true);
    let receipt = queue.receipt(&binding).unwrap().unwrap();
    assert!(receipt.canonical_published);
    assert!(!receipt.cleanup_complete);
    assert!(receipt.stage_handoff_submitted);
    assert!(queue.recovery_pending().unwrap());
    assert!(matches!(
        queue.ensure_write_admission(),
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::Busy
        })
    ));
    assert_eq!(
        queue.acknowledge_publication(&binding),
        Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection
        })
    );
    assert!(queue.recovery_pending().unwrap());
    for _ in 0..2 {
        assert_eq!(
            reconcile_model_publication(&service, &queue, &binding).unwrap(),
            ModelPublicationReconciliation::PublishedCleanupPending { model_id }
        );
    }
    assert_eq!(
        std::fs::read(&evidence).unwrap(),
        b"retained cleanup residue"
    );
    queue.mark_published(&binding, None, true, true);
    queue.acknowledge_publication(&binding).unwrap();
    assert!(!queue.recovery_pending().unwrap());
}
