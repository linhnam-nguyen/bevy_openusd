//! Test-only helpers attached to the owning production module.
use super::*;

pub(crate) fn apply_prepared_activation_for_test(
    world: &mut World,
    request: &ProjectActivationRequest,
    target: Result<Option<crate::project::service::ProjectStageActivationTarget>, String>,
) -> Option<ProjectActivationReply> {
    let target = target.map(|target| {
        target.map(|target| PreparedTarget {
            target,
            preview: None,
            _cache_pin: None,
            source: None,
        })
    });
    match apply_prepared_activation(world, request, target) {
        ActivationProgress::Reply(reply) => Some(reply),
        ActivationProgress::Deferred => None,
    }
}

pub(crate) fn continue_deferred_stage_activation_for_test(world: &mut World) {
    continue_deferred_stage_activation(world);
}

pub(crate) fn apply_cached_preview_for_test(
    world: &mut World,
    request: &ProjectActivationRequest,
    target: crate::project::service::ProjectStageActivationTarget,
    preview: crate::viewport::rendering::residency::activation_preview::PreparedCachePreview,
) {
    world.insert_resource(input_lock_for(request));
    let progress = apply_prepared_activation(
        world,
        request,
        Ok(Some(PreparedTarget {
            target,
            preview: Some(preview),
            _cache_pin: None,
            source: None,
        })),
    );
    assert!(matches!(progress, ActivationProgress::Deferred));
}

pub(crate) fn publish_prepared_metadata_for_test(
    world: &mut World,
    request: &ProjectActivationRequest,
    candidate: CandidateReadModel,
) {
    publish_prepared_metadata(world, request, candidate);
}

pub(crate) fn dispatch_target_and_metadata_for_test(
    world: &mut World,
    request: ProjectActivationRequest,
    target: crate::project::service::ProjectStageActivationTarget,
    read_model: CandidateReadModel,
) {
    use std::sync::{Arc, Mutex, mpsc::sync_channel};

    let (send, receiver) = sync_channel(2);
    send.send(PreparedActivationUpdate::Target(
        PreparedProjectActivation {
            request: request.clone(),
            target: Ok(Some(PreparedTarget {
                target,
                preview: None,
                _cache_pin: None,
                source: None,
            })),
        },
    ))
    .expect("queue prepared target");
    send.send(PreparedActivationUpdate::Metadata {
        request,
        read_model,
    })
    .expect("queue optional metadata behind target");
    world.insert_resource(ProjectStageActivationRuntime {
        preparation: super::super::ProjectActivationPreparation {
            requests: Arc::new(super::super::LatestActivationQueue::new()),
            receiver: Mutex::new(receiver),
            cancellation: Arc::new(super::super::ActivationCancellation::default()),
        },
        _cache_warm: Default::default(),
    });
    process_project_activations(world);
}
