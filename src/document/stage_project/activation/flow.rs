//! Main-world admission, activation, and reply flow for Project stages.
//!
//! The preparation worker owns filesystem and cache work. This module owns the
//! main-world ordering rule: admit requests first, then commit only a prepared
//! result that still matches the session's newest command.

use bevy::prelude::World;
use project_protocol::ProjectActivationReply;
use viewport_streaming::ProjectActivationRequest;

use crate::api::RenderServerInterface;
use crate::project::service::ProjectStageActivation;
use crate::viewport::rendering::residency::activation_preview::WarmScenePreview;
use crate::viewport::stage::{
    CandidateReadModel, StageActivationInputLock, StageInstallMode,
    activate_open_stage_with_cache_context_for_generation,
};

use super::support::{
    cache_context_for, publish_activation_result, rollback_cache_bootstrap, scene_owner_id,
};
use super::{
    PreparedActivationUpdate, PreparedProjectActivation, PreparedTarget,
    ProjectActivationAuthorityRuntime, ProjectStageActivationRuntime,
};

/// Submits queued Project activations for preparation and applies prepared
/// results on the Bevy main world.
///
/// The candidate Stage is opened before the current LiveStage is replaced, so
/// a failed activation leaves the previous renderer state untouched.
pub(super) fn process_project_activations(world: &mut World) {
    let Some(interface_resource) = world.get_resource::<RenderServerInterface>() else {
        return;
    };
    let interface = interface_resource.shared();

    while let Some(request) = interface.pop_project_activation() {
        let admitted = world
            .resource_mut::<ProjectActivationAuthorityRuntime>()
            .0
            .observe_request(&request.session_id.0, &request.command);
        if !admitted {
            let command = request.command.clone();
            publish_activation_result(
                &interface,
                request,
                ProjectActivationReply::failed(
                    &command,
                    "stale Project activation request was ignored",
                ),
            );
            continue;
        }
        if let Some(pending) = world.remove_resource::<super::PendingCanonicalStageActivation>() {
            abort_deferred(world, &pending);
            let reply = stale_completion_reply(&pending.request.command);
            publish_activation_result(&interface, pending.request, reply);
        }
        let prepare_preview = world.contains_resource::<crate::app::headless::OffscreenTarget>();
        world.insert_resource(input_lock_for(&request));
        let semantic_config = CandidateReadModel::effective_semantic_config(world);
        let submit_result = world.resource::<ProjectStageActivationRuntime>().submit(
            request,
            prepare_preview,
            semantic_config,
        );
        if let Some(request) = submit_result {
            let command = request.command.clone();
            publish_activation_result(
                &interface,
                request,
                ProjectActivationReply::failed(
                    &command,
                    "stale Project activation was superseded by a newer request",
                ),
            );
        }
    }

    while let Some(prepared) = world
        .resource::<ProjectStageActivationRuntime>()
        .take_prepared()
    {
        match prepared {
            PreparedActivationUpdate::Target(prepared) => {
                publish_prepared_result(world, &interface, prepared)
            }
            PreparedActivationUpdate::Metadata {
                request,
                read_model,
            } => {
                publish_prepared_metadata(world, &request, read_model);
            }
        }
    }
}

fn publish_prepared_metadata(
    world: &mut World,
    request: &ProjectActivationRequest,
    mut read_model: CandidateReadModel,
) {
    let Some(pending) = world.get_resource::<super::PendingCanonicalStageActivation>() else {
        return;
    };
    if pending.request.session_id != request.session_id
        || pending.request.command != request.command
        || read_model.info.activation_generation != request.command.generation
        || !request_is_current(world, request)
        || !read_model.matches_pending(world)
    {
        return;
    }
    // Configuration may have changed since the request was queued. Drop only
    // the incompatible BIM component before any source/descriptor validation.
    read_model.reconcile_semantic_config(world);
    if !read_model.has_metadata()
        || !read_model.is_qualified_for(&pending.target)
        || !request_is_current(world, request)
    {
        return;
    }
    read_model.install_if_pending(world);
}

fn publish_prepared_result(
    world: &mut World,
    interface: &viewport_streaming::RenderServerInterface,
    prepared: PreparedProjectActivation,
) {
    if let ActivationProgress::Reply(reply) =
        apply_prepared_activation(world, &prepared.request, prepared.target)
    {
        release_input_lock(world, &prepared.request);
        publish_activation_result(interface, prepared.request, reply);
    }
}

enum ActivationProgress {
    Reply(ProjectActivationReply),
    Deferred,
}

/// Applies one prepared completion through the production Bevy-world
/// authority. The currency check is intentionally before Stage installation,
/// so a late completion cannot mutate any stage-derived resource.
fn apply_prepared_activation(
    world: &mut World,
    request: &ProjectActivationRequest,
    target: Result<Option<PreparedTarget>, String>,
) -> ActivationProgress {
    let command = request.command.clone();
    if !request_is_current(world, request) {
        return ActivationProgress::Reply(stale_completion_reply(&command));
    }
    if world
        .get_non_send::<usd_bevy::LiveStage>()
        .is_some_and(usd_bevy::LiveStage::is_authoring_frozen)
    {
        return ActivationProgress::Reply(ProjectActivationReply::failed(
            &command,
            "the active document is already leased for publication",
        ));
    }
    if world
        .get_non_send::<usd_bevy::LiveStage>()
        .is_some_and(|stage| !stage.snapshot_persisted_changes().is_empty())
    {
        return ActivationProgress::Reply(ProjectActivationReply::failed(
            &command,
            "Save the active document before switching scenes.",
        ));
    }
    match target {
        Ok(None) => ActivationProgress::Reply(commit_empty_activation(world, request, &command)),
        Ok(Some(target)) => activate_prepared_stage(world, request, &command, target),
        Err(error) => ActivationProgress::Reply(ProjectActivationReply::failed(&command, error)),
    }
}

fn commit_empty_activation(
    world: &mut World,
    request: &ProjectActivationRequest,
    command: &project_protocol::ProjectActivationCommand,
) -> ProjectActivationReply {
    crate::viewport::stage::clear_active_stage_for_generation(world, command.generation);
    if world
        .resource_mut::<ProjectActivationAuthorityRuntime>()
        .0
        .commit(&request.session_id.0, command)
    {
        ProjectActivationReply::activated(command)
    } else {
        stale_completion_reply(command)
    }
}

fn activate_prepared_stage(
    world: &mut World,
    request: &ProjectActivationRequest,
    command: &project_protocol::ProjectActivationCommand,
    prepared: PreparedTarget,
) -> ActivationProgress {
    let PreparedTarget {
        target,
        preview,
        _cache_pin: mut cache_pin,
        source,
    } = prepared;
    let mut seed_preview = None;
    if let Some(preview) = preview {
        if preview.supports_presentation()
            && (world.get_non_send::<usd_bevy::LiveStage>().is_some()
                || preview.has_rigid_playback())
            && scene_cache_qualified(&target)
        {
            match WarmScenePreview::install(world, command.generation, preview) {
                Ok(()) => {
                    if let Some(candidate) = CandidateReadModel::pending(&target, command.generation) {
                        candidate.install_pending(world);
                        if let Some(domain) =
                            WarmScenePreview::cached_domain(world, command.generation)
                        {
                            if let Some(mut candidate) =
                                world.get_resource_mut::<CandidateReadModel>()
                            {
                                candidate.install_cached_clock(domain);
                            }
                        }
                    }
                    world.insert_resource(super::PendingCanonicalStageActivation {
                        request: request.clone(),
                        target,
                        wait_for_next_update: true,
                        warm: true,
                        _cache_pin: cache_pin,
                        seed_preview: None,
                        source,
                    });
                    return ActivationProgress::Deferred;
                }
                Err(retention) => cache_pin = Some(retention),
            }
        } else {
            seed_preview = Some(preview);
        }
    }
    if let Some(scene_cache) = target.scene_cache.as_ref() {
        let presentation = crate::document::stage_project::stage_presentation_context_from_project(
            target.presentation.clone(),
        );
        let installed =
            crate::viewport::stage::install_scene_cache_bootstrap_with_presentation_before_stage_open(
                world,
                &target.project_root,
                scene_cache,
                Some(presentation),
            );
        if installed {
            if let Some(candidate) = CandidateReadModel::pending(&target, command.generation) {
                candidate.install_pending(world);
            }
            world.insert_resource(super::PendingCanonicalStageActivation {
                request: request.clone(),
                target,
                wait_for_next_update: true,
                warm: false,
                _cache_pin: cache_pin,
                seed_preview,
                source,
            });
            return ActivationProgress::Deferred;
        }
    }
    // Metadata can have its own descriptor when geometry is unavailable.
    // Reserve the read plane for either path, even if its optional message
    // never arrives. The ordinary next-update continuation stays ungated.
    let candidate = CandidateReadModel::pending(&target, command.generation);
    if candidate.is_some() || source.is_some() || seed_preview.is_some() {
        if let Some(candidate) = candidate { candidate.install_pending(world); }
        world.insert_resource(super::PendingCanonicalStageActivation {
            request: request.clone(),
            target,
            wait_for_next_update: true,
            warm: true,
            _cache_pin: cache_pin,
            seed_preview,
            source,
        });
        return ActivationProgress::Deferred;
    }
    let activation = match ProjectStageActivation::open(command, target.clone()) {
        Ok(activation) => activation,
        Err(error) => {
            return ActivationProgress::Reply(ProjectActivationReply::failed(command, error));
        }
    };
    if !request_is_current(world, request) {
        return ActivationProgress::Reply(stale_completion_reply(command));
    }
    let cache_context = cache_context_for(&target);
    let scene_owner_id = match &target.target {
        project_protocol::ProjectStageTarget::Scene(scene_id)
        | project_protocol::ProjectStageTarget::ProjectRoot(usd_project::ProjectRoot::Scene(
            scene_id,
        )) => Some(scene_id.clone()),
        _ => None,
    };
    match activate_open_stage_with_cache_context_for_generation(
        world,
        target.path,
        activation.into_live_stage(),
        cache_context,
        target.scene_cache.clone(),
        Some(target.project_root.clone()),
        scene_owner_id,
        Some(target.archive_paths.clone()),
        command.generation,
        crate::document::stage_project::stage_presentation_context_from_project(
            target.presentation,
        ),
        StageInstallMode::Fresh,
    ) {
        Ok(()) => {
            if world
                .resource_mut::<ProjectActivationAuthorityRuntime>()
                .0
                .commit(&request.session_id.0, command)
            {
                ActivationProgress::Reply(ProjectActivationReply::activated(command))
            } else {
                ActivationProgress::Reply(stale_completion_reply(command))
            }
        }
        Err(error) => ActivationProgress::Reply(ProjectActivationReply::failed(command, error)),
    }
}

/// Opens a cache-first canonical Stage only after the bootstrap update has
/// completed. The final protocol reply is emitted here, never at bootstrap.
pub(super) fn continue_deferred_stage_activation(world: &mut World) {
    let Some(mut pending) = world.remove_resource::<super::PendingCanonicalStageActivation>()
    else {
        return;
    };
    let activation = pending.request.command.generation;
    if pending.warm && WarmScenePreview::cached_domain(world, activation).is_some() {
        // Retire the cached writer before waiting for paint or accepting input.
        // A superseded request cannot keep presenting its previous pose.
        if !request_is_current(world, &pending.request) {
            abort_deferred(world, &pending);
            release_input_lock(world, &pending.request);
            if let Some(interface) = world.get_resource::<RenderServerInterface>() {
                let reply = stale_completion_reply(&pending.request.command);
                publish_activation_result(&interface.shared(), pending.request, reply);
            }
            return;
        }
        let descriptor_current = pending.target.scene_cache.as_ref().is_some_and(|cache| {
            crate::cache::SceneCacheStore::new(&pending.target.project_root)
                .read_metadata_descriptor_is_current(&cache.descriptor)
        });
        if !descriptor_current {
            WarmScenePreview::take(world, activation);
            CandidateReadModel::take(world, activation);
        }
    }
    if pending.wait_for_next_update {
        pending.wait_for_next_update = false;
        world.insert_resource(pending);
        return;
    }

    let can_open = if pending.warm {
        WarmScenePreview::may_open(world, pending.request.command.generation)
    } else if let Some(mut gate) =
        world.get_resource_mut::<crate::viewport::stage::CachePresentationGate>()
    {
        gate.can_open_stage()
    } else if let Some(scene_cache) = pending.target.scene_cache.as_ref() {
        let mut gate = crate::viewport::stage::CachePresentationGate::waiting(
            scene_cache.descriptor.scene_id,
            scene_cache.descriptor.generation,
        );
        let can_open = gate.can_open_stage();
        world.insert_resource(gate);
        can_open
    } else {
        true
    };
    if !can_open {
        world.insert_resource(pending);
        return;
    }

    // Poll the bounded source job without blocking the rendering world. A
    // Capture is advisory. Once presentation permits canonical open, an
    // unfinished, disconnected or rejected capture takes the ordinary path.
    let prepared_source = match pending.source.as_mut() {
        Some(source) => match source.get_mut().map(|rx| rx.try_recv()) {
            Ok(Ok(Ok(source))) => Some(source),
            Ok(Ok(Err(error))) => {
                log::debug!("prepared USD source unavailable: {error}");
                None
            }
            Ok(Err(std::sync::mpsc::TryRecvError::Empty))
                if pending.warm
                    && WarmScenePreview::waiting_for_source(
                        world,
                        pending.request.command.generation,
                    ) =>
            {
                // While source capture is in flight, the bounded preview
                // can play. Never prolong activation past its existing deadline.
                world.insert_resource(pending);
                return;
            }
            _ => None,
        },
        None => None,
    };
    pending.source = None;
    let Some(interface) = world
        .get_resource::<RenderServerInterface>()
        .map(RenderServerInterface::shared)
    else {
        world.insert_resource(pending);
        return;
    };
    let command = pending.request.command.clone();
    release_input_lock(world, &pending.request);
    if !request_is_current(world, &pending.request) {
        abort_deferred(world, &pending);
        publish_activation_result(
            &interface,
            pending.request,
            stale_completion_reply(&command),
        );
        return;
    }

    let scene_owner_id = scene_owner_id(&pending.target);
    let activation = match ProjectStageActivation::open_with_prepared_source(
        &command,
        pending.target.clone(),
        prepared_source,
        &crate::cache::layer_mirror::active_binary_backing_qualification(),
    ) {
        Ok(activation) => activation,
        Err(error) => {
            abort_deferred(world, &pending);
            publish_activation_result(
                &interface,
                pending.request,
                ProjectActivationReply::failed(&command, error),
            );
            return;
        }
    };
    let warm_preview = if pending.warm {
        WarmScenePreview::take(world, command.generation)
    } else {
        None
    };
    let mut target = pending.target;
    let stage = activation.into_live_stage();
    let rollback_target = target.clone();
    let candidate = crate::viewport::stage::CandidateReadModel::take(world, command.generation);
    let geometry_descriptor = target.scene_cache.as_ref().map(|cache| &cache.descriptor);
    // An unavailable pending plane must not seed canonical semantics or
    // overwrite canonical selection with an empty provisional selection.
    let read_descriptor = candidate
        .as_ref()
        .filter(|candidate| candidate.has_metadata())
        .map(CandidateReadModel::descriptor);
    let geometry_matches = geometry_descriptor
        .is_some_and(|descriptor| cache_matches_canonical(&target, descriptor, &stage));
    let reads_match = read_descriptor.is_some_and(|descriptor| {
        if Some(descriptor) == geometry_descriptor {
            geometry_matches
        } else {
            cache_matches_canonical(&target, descriptor, &stage)
        }
    });
    bevy::log::info!(generation = command.generation, geometry_matches, reads_match,
        "[project-loading] canonical_cache_reconciliation");
    if !request_is_current(world, &pending.request) {
        if !pending.warm {
            rollback_cache_bootstrap(world, &rollback_target);
        }
        publish_activation_result(
            &interface,
            pending.request,
            stale_completion_reply(&command),
        );
        return;
    }
    if !geometry_matches {
        target.scene_cache = None;
    }
    let path = target.path.clone();
    let cache_context = cache_context_for(&target);
    let scene_cache = target.scene_cache.clone();
    let project_root = target.project_root.clone();
    let archive_paths = target.archive_paths.clone();
    let presentation = crate::document::stage_project::stage_presentation_context_from_project(
        target.presentation.clone(),
    );
    let result = activate_open_stage_with_cache_context_for_generation(
        world,
        path,
        stage,
        cache_context,
        scene_cache,
        Some(project_root),
        scene_owner_id,
        Some(archive_paths),
        command.generation,
        presentation,
        if pending.warm {
            StageInstallMode::Fresh
        } else {
            StageInstallMode::ContinueCacheFirst
        },
    );
    let reply = match result {
        Ok(())
            if world
                .resource_mut::<ProjectActivationAuthorityRuntime>()
                .0
                .commit(&pending.request.session_id.0, &command) =>
        {
            if let Some(candidate) = candidate.filter(|_| reads_match) {
                let cached = candidate.cached_clock().filter(|_| {
                    geometry_matches && warm_preview.is_some() && candidate.cached_playback_ready()
                });
                if let Some(cached) = cached {
                    let identity = world
                        .get_non_send::<usd_bevy::LiveStage>()
                        .map(usd_bevy::LiveStage::stage_identity);
                    if let Some(mut clock) =
                        world.get_resource_mut::<crate::animation::UsdStageTime>()
                    {
                        clock.prepare_cached_handoff(cached, identity);
                    }
                    if let Some(mut stage_time) = world.get_resource_mut::<usd_bevy::StageTime>() {
                        stage_time.current = cached.current_time_code();
                    }
                } else if let Some(domain) = candidate.timeline_domain() {
                    let identity = world
                        .get_non_send::<usd_bevy::LiveStage>()
                        .map(usd_bevy::LiveStage::stage_identity);
                    if let Some(mut clock) =
                        world.get_resource_mut::<crate::animation::UsdStageTime>()
                    {
                        clock.reset_for_stage(identity);
                        clock.prepare_domain_preview(Some(domain));
                    }
                    if let Some(mut stage_time) = world.get_resource_mut::<usd_bevy::StageTime>() {
                        stage_time.current = domain.start_time_code;
                    }
                }
                if let Some(mut semantic) =
                    world.get_resource_mut::<crate::semantic::viewport::SemanticSyncState>()
                {
                    semantic.prepare_canonical_initial(candidate.semantic, command.generation);
                }
                let mut selection = candidate.selection.0;
                if let Some(index) =
                    world.get_resource::<crate::viewport::rendering::scene::SceneAnchorIndex>()
                {
                    selection
                        .targets
                        .retain(|anchor| index.contains_logical_anchor(anchor));
                    if selection
                        .primary
                        .as_ref()
                        .is_some_and(|anchor| !selection.targets.contains(anchor))
                    {
                        selection.primary = selection.targets.first().cloned();
                    }
                } else {
                    selection = Default::default();
                }
                if let Some(mut pending) = world
                    .get_resource_mut::<crate::viewport::stage::PendingActivationPresentation>(
                ) {
                    pending.selection = Some(selection);
                }
            }
            let seed_current = geometry_matches
                && target.scene_cache.as_ref().is_some_and(|cache| {
                    world.get_resource::<crate::viewport::stage::SceneCachePresentation>()
                        .is_some_and(|installed| {
                            installed.scene_id == cache.descriptor.scene_id
                                && installed.generation == cache.descriptor.generation
                        })
                });
            if (warm_preview.is_some() || pending.seed_preview.is_some()) && !seed_current {
                bevy::log::info!(generation = command.generation,
                    "[project-loading] mesh_seeds_rejected_by_canonical_install");
            }
            if seed_current {
                if let Some(preview) = warm_preview {
                    preview.reuse_meshes(world);
                }
                if let Some(prepared) = pending.seed_preview {
                    prepared.reuse_meshes(world);
                }
            }
            ProjectActivationReply::activated(&command)
        }
        Ok(()) => {
            if world
                .get_resource::<crate::viewport::stage::StageInfo>()
                .is_some_and(|info| info.activation_generation == command.generation)
            {
                crate::viewport::stage::clear_active_stage_for_generation(
                    world,
                    command.generation,
                );
            }
            stale_completion_reply(&command)
        }
        Err(error) => {
            if !pending.warm {
                rollback_cache_bootstrap(world, &rollback_target);
            }
            ProjectActivationReply::failed(&command, error)
        }
    };
    publish_activation_result(&interface, pending.request, reply);
}

fn scene_cache_qualified(target: &crate::project::service::ProjectStageActivationTarget) -> bool {
    let Some(cache) = &target.scene_cache else {
        return false;
    };
    crate::cache::SceneCacheStore::new(&target.project_root)
        .load_descriptor(cache.descriptor.scene_id)
        .is_ok_and(|current| current.as_ref() == Some(&cache.descriptor))
}

fn cache_matches_canonical(
    target: &crate::project::service::ProjectStageActivationTarget,
    descriptor: &crate::cache::contract::SceneCacheDescriptorV3,
    stage: &usd_bevy::LiveStage,
) -> bool {
    let store = crate::cache::SceneCacheStore::new(&target.project_root);
    store.read_metadata_descriptor_is_current(descriptor)
        && crate::cache::identity::scene_revision_identity_from_snapshot(
            &target.project_root,
            descriptor.scene_id,
            viewport_protocol::RuntimeProfile::NativeMedium,
            descriptor.config_hash,
            stage,
        )
        .is_ok_and(|identity| descriptor.revision_identity == Some(identity.digest()))
        && store.read_metadata_descriptor_is_current(descriptor)
}

fn abort_deferred(world: &mut World, pending: &super::PendingCanonicalStageActivation) {
    crate::viewport::stage::CandidateReadModel::take(world, pending.request.command.generation);
    if pending.warm {
        WarmScenePreview::take(world, pending.request.command.generation);
    } else {
        rollback_cache_bootstrap(world, &pending.target);
    }
}

fn input_lock_for(request: &ProjectActivationRequest) -> StageActivationInputLock {
    StageActivationInputLock {
        session: request.session_id.clone(),
        request_id: request.command.request_id.clone(),
    }
}

fn request_is_current(world: &World, request: &ProjectActivationRequest) -> bool {
    world
        .resource::<ProjectActivationAuthorityRuntime>()
        .0
        .is_current(&request.session_id.0, &request.command)
        && world
            .get_resource::<RenderServerInterface>()
            .is_none_or(|interface| interface.shared().project_activation_is_latest(request))
}

fn release_input_lock(world: &mut World, request: &ProjectActivationRequest) {
    if world
        .get_resource::<StageActivationInputLock>()
        .is_some_and(|lock| {
            lock.session == request.session_id && lock.request_id == request.command.request_id
        })
    {
        world.remove_resource::<StageActivationInputLock>();
    }
}

fn stale_completion_reply(
    command: &project_protocol::ProjectActivationCommand,
) -> ProjectActivationReply {
    ProjectActivationReply::failed(command, "stale Project activation completion was ignored")
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/stage/project/activation/flow_test_support.rs"]
pub(super) mod test_support;
