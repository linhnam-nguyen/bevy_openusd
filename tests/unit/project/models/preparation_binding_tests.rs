use super::*;
use project_protocol::ProjectWriteTarget;

#[test]
fn wrong_binding_cannot_consume_prepared_artifact() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("model.usda");
    std::fs::write(
        &source,
        "#usda 1.0\n( defaultPrim = \"Model\" )\ndef Xform \"Model\" {}\n",
    )
    .unwrap();
    let project_id = usd_project::ProjectId::new_v4();
    let scene = usd_project::SceneId::new_v4();
    let binding = ModelPreparationBinding {
        source: LocalSelectionToken::new("first".to_owned()),
        operation_id: "operation".into(),
        generation: 1,
        project_id,
        target: ProjectWriteTarget::Scene(scene),
    };
    let context = PreparationContext {
        parent_scene: scene,
        branch: Some("main".into()),
        head: None,
    };
    let queue = ProjectModelPreparationQueue::default();
    let result = queue.prepare_bound(
        binding.clone(),
        source.clone(),
        Arc::new(AtomicBool::new(false)),
        Instant::now() + Duration::from_secs(60),
        context.clone(),
    );
    assert!(result.inspection.is_ok());
    let mut wrong = binding.clone();
    wrong.source = LocalSelectionToken::new("second".to_owned());
    assert!(
        queue
            .take_matching("operation", 1, Some(&wrong), &source, Some(&context))
            .is_none()
    );
    wrong = binding.clone();
    wrong.target = ProjectWriteTarget::Project(project_id);
    assert!(
        queue
            .take_matching("operation", 1, Some(&wrong), &source, Some(&context))
            .is_none()
    );
    assert!(
        queue
            .take_matching("operation", 2, Some(&binding), &source, Some(&context))
            .is_none()
    );
    assert!(queue.take_prepared("operation", 1).is_none());
    let artifact = queue
        .take_matching("operation", 1, Some(&binding), &source, Some(&context))
        .unwrap();
    std::fs::write(&source, "#usda 1.0\ndef Xform \"Changed\" {}\n").unwrap();
    assert!(
        artifact
            .revalidate(&source, project_id, &binding.target)
            .is_err()
    );
}

#[test]
fn canonical_receipt_retains_identity_without_live_completion() {
    let queue = ProjectModelPreparationQueue::default();
    let scene = usd_project::SceneId::new_v4();
    let binding = ModelPreparationBinding {
        source: LocalSelectionToken::new("receipt".to_owned()),
        operation_id: "operation".into(),
        generation: 1,
        project_id: usd_project::ProjectId::new_v4(),
        target: ProjectWriteTarget::Scene(scene),
    };
    let context = PreparationContext {
        parent_scene: scene,
        branch: None,
        head: None,
    };
    let model_id = usd_project::ModelId::new_v4();
    queue
        .begin_publication(&binding, context.clone(), model_id)
        .unwrap();
    queue.mark_published(&binding, None, true, false);
    let receipt = queue.receipt(&binding).unwrap().unwrap();
    assert_eq!(receipt.model_id, model_id);
    assert!(
        receipt.canonical_published && receipt.cleanup_complete && !receipt.stage_handoff_submitted
    );
    assert!(
        queue
            .begin_publication(&binding, context, model_id)
            .is_err()
    );
}

#[test]
fn definitive_failures_can_be_acknowledged_but_unknown_and_incomplete_cannot() {
    use super::super::wrapper::TransactionFailure;
    let queue = ProjectModelPreparationQueue::default();
    let scene = usd_project::SceneId::new_v4();
    let binding = ModelPreparationBinding {
        source: LocalSelectionToken::new("receipt-outcome"),
        operation_id: "operation".into(),
        generation: 1,
        project_id: usd_project::ProjectId::new_v4(),
        target: ProjectWriteTarget::Scene(scene),
    };
    let context = PreparationContext {
        parent_scene: scene,
        branch: None,
        head: None,
    };
    for failure in [
        TransactionFailure::RejectedBeforeMutation,
        TransactionFailure::RolledBack,
    ] {
        queue
            .begin_publication(&binding, context.clone(), usd_project::ModelId::new_v4())
            .unwrap();
        assert!(queue.acknowledge_publication(&binding).is_err());
        queue.mark_failed(&binding, failure);
        assert_eq!(
            queue.receipt(&binding).unwrap().unwrap().failure,
            Some(failure)
        );
        assert_eq!(
            queue.receipt(&binding).unwrap().unwrap().failure,
            Some(failure)
        );
        queue.acknowledge_publication(&binding).unwrap();
        queue.acknowledge_publication(&binding).unwrap();
    }
    queue
        .begin_publication(&binding, context, usd_project::ModelId::new_v4())
        .unwrap();
    queue.mark_failed(&binding, TransactionFailure::RollbackIncomplete);
    assert!(queue.acknowledge_publication(&binding).is_err());
    assert!(queue.receipt(&binding).unwrap().is_some());
}
