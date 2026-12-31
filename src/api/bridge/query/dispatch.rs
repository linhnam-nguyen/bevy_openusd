use crate::viewport::presentation::queues::CommandOrigin;
use std::time::Instant;

use bevy::prelude::*;
use viewport_protocol::{
    HierarchySource, PROTOCOL_VERSION, ViewportCommand, ViewportEvent, ViewportEventEnvelope,
};

use super::super::bim::properties_lifecycle::{PendingBimProperties, semantic_snapshot_is_stale};
use super::super::bim::{properties as bim_properties, search as bim_search};
use super::super::helpers::reject_for_origin;
use super::super::state::{SceneSearchRequest, SceneSearchRequests};
use crate::api::query::SceneQueryService;
use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
use crate::bim::BimProvenanceService;
use crate::diagnostics::performance::RendererCounters;
use crate::viewport::rendering::scene::SelectedTargets;
use crate::viewport::rendering::scene::{
    ActiveHierarchyProvider, ClassificationProjectionKey, CurrentHierarchyProjection,
    SceneAnchorIndex, refresh_projection_visibility,
};
use crate::viewport::stage::{StageHandle, StageInfo};

use bevy::ecs::system::SystemParam;

#[derive(SystemParam)]
pub(crate) struct SceneQueryToolParams<'w, 's> {
    commands: Commands<'w, 's>,
    interaction: Option<ResMut<'w, crate::viewport::navigation::interaction::InteractionState>>,
    import_reposition:
        Option<ResMut<'w, crate::viewport::navigation::import_reposition::ImportRepositionState>>,
    input: Option<Res<'w, crate::viewport::navigation::input::ViewportNavigationInput>>,
    section_box: Option<ResMut<'w, crate::viewport::navigation::section_box::SectionBoxState>>,
    crop: Option<ResMut<'w, crate::viewport::navigation::section_box::crop::ViewportCrop>>,
}

#[derive(SystemParam)]
pub(crate) struct SceneQuerySemanticParams<'w> {
    semantic: Option<Res<'w, crate::semantic::viewport::SemanticSyncState>>,
    semantic_diff: Option<Res<'w, crate::semantic::viewport::SemanticDiffState>>,
    stage: Option<NonSend<'w, usd_bevy::LiveStage>>,
    pending_changes: Option<Res<'w, usd_bevy::PendingStageChanges>>,
    stage_handle: Option<Res<'w, StageHandle>>,
    stage_info: Option<Res<'w, StageInfo>>,
    pending_activation: Option<ResMut<'w, crate::viewport::stage::PendingActivationPresentation>>,
    candidate: Option<Res<'w, crate::viewport::stage::CandidateReadModel>>,
}

/// Uses the same page, search and BIM services as the canonical route, but
/// reads only the currently admitted candidate. No canonical write/provider
/// mutation can pass this boundary.
#[allow(clippy::too_many_arguments)]
fn dispatch_candidate_query(
    candidate: &crate::viewport::stage::CandidateReadModel,
    command: ViewportCommand,
    request_id: String,
    origin: &CommandOrigin,
    service: &SceneQueryService,
    requests: &mut SceneSearchRequests,
    outbox: &mut ViewportEventOutbox,
    counters: &mut Option<ResMut<RendererCounters>>,
) {
    let generation = candidate.info.activation_generation;
    let projection = &candidate.projection;
    match command {
        ViewportCommand::RequestSceneChildren {
            parent,
            page,
            page_size,
        } => {
            if !candidate.index.logical_hierarchy_available() {
                reject_for_origin(
                    outbox,
                    origin,
                    request_id,
                    "Candidate hierarchy is not qualified".to_owned(),
                );
            } else if let Some(page) =
                projection.prim_children_page(parent.as_ref(), page, page_size)
            {
                outbox.push(ViewportEventEnvelope::new(
                    Some(request_id),
                    ViewportEvent::SceneChildren { page },
                ));
            } else {
                reject_for_origin(
                    outbox,
                    origin,
                    request_id,
                    "Candidate hierarchy page is unavailable".to_owned(),
                );
            }
        }
        ViewportCommand::RequestHierarchyChildren {
            source,
            parent_id,
            page,
            page_size,
        } => {
            if !candidate.index.logical_hierarchy_available() || source != projection.source() {
                reject_for_origin(
                    outbox,
                    origin,
                    request_id,
                    "Candidate hierarchy provider is unavailable".to_owned(),
                );
            } else {
                match projection.children_page(parent_id.as_ref(), page, page_size) {
                    Ok(page) => outbox.push(ViewportEventEnvelope::new(
                        Some(request_id),
                        ViewportEvent::HierarchyChildren { source, page },
                    )),
                    Err(error) => reject_for_origin(outbox, origin, request_id, error),
                }
            }
        }
        ViewportCommand::SearchScene {
            query,
            offset,
            limit,
        } => {
            submit_candidate_search(
                candidate,
                request_id,
                origin,
                query,
                offset,
                limit,
                HierarchySource::Prim,
                false,
                service,
                requests,
                outbox,
                counters,
            );
        }
        ViewportCommand::SearchHierarchy {
            source,
            query,
            offset,
            limit,
        } => {
            submit_candidate_search(
                candidate, request_id, origin, query, offset, limit, source, true, service,
                requests, outbox, counters,
            );
        }
        ViewportCommand::SearchBim { query } => bim_search::dispatch(
            request_id,
            origin,
            query,
            Some(&candidate.semantic),
            generation,
            service,
            requests,
            outbox,
            counters,
        ),
        ViewportCommand::RequestBimProperties => bim_properties::dispatch_read_only(
            request_id,
            origin,
            Some(&candidate.selection),
            Some(&candidate.semantic),
            Some(&candidate.index),
            outbox,
        ),
        ViewportCommand::RequestBimPropertyProvenance {
            target,
            property,
            history_head,
        } => {
            bim_properties::emit_unavailable(request_id, target, property, history_head, outbox);
        }
        _ => reject_for_origin(
            outbox,
            origin,
            request_id,
            "Candidate is read-only until canonical activation".to_owned(),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn submit_candidate_search(
    candidate: &crate::viewport::stage::CandidateReadModel,
    request_id: String,
    origin: &CommandOrigin,
    query: String,
    offset: u32,
    limit: u32,
    source: HierarchySource,
    generic: bool,
    service: &SceneQueryService,
    requests: &mut SceneSearchRequests,
    outbox: &mut ViewportEventOutbox,
    counters: &mut Option<ResMut<RendererCounters>>,
) {
    if !candidate.index.logical_hierarchy_available() || candidate.projection.source() != source {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Candidate hierarchy is not qualified".to_owned(),
        );
        return;
    }
    let query_text = query.clone();
    if service.submit_search(
        request_id.clone(),
        origin.clone(),
        query,
        offset,
        limit,
        candidate.projection.snapshot(),
        source,
        generic,
        candidate.info.activation_generation,
    ) {
        requests.pending.clear();
        requests.pending.insert(
            request_id,
            SceneSearchRequest {
                origin: origin.clone(),
                query: query_text,
                offset,
                submitted_at: Instant::now(),
            },
        );
        if let Some(counter) = counters {
            counter.query_requests += 1;
        }
    } else {
        if let Some(counter) = counters {
            counter.query_failures += 1;
        }
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Candidate search worker is unavailable".to_owned(),
        );
    }
}

/// Routes scene-query commands to the current hierarchy projection.
pub(crate) fn dispatch_scene_query_commands(
    mut inbox: ResMut<ViewportCommandInbox>,
    scene_index: Res<SceneAnchorIndex>,
    mut current_projection: ResMut<CurrentHierarchyProjection>,
    mut provider: Option<ResMut<ActiveHierarchyProvider>>,
    mut bim_classification: Option<
        ResMut<crate::viewport::rendering::scene::BimClassificationRecipeState>,
    >,
    semantic_params: SceneQuerySemanticParams,
    selection: Option<Res<SelectedTargets>>,
    scene_query: Res<SceneQueryService>,
    bim_provenance: Option<Res<BimProvenanceService>>,
    mut search_requests: ResMut<SceneSearchRequests>,
    mut outbox: ResMut<ViewportEventOutbox>,
    mut counters: Option<ResMut<RendererCounters>>,
    mut pending_bim_properties: Option<ResMut<PendingBimProperties>>,
    mut tools: SceneQueryToolParams,
    authority: crate::viewport::navigation::interaction::ControllerAuthority,
) {
    let activation_generation = semantic_params
        .stage_info
        .as_ref()
        .map_or(0, |info| info.activation_generation);
    let semantic = semantic_params.semantic;
    let semantic_diff = semantic_params.semantic_diff;
    let stage = semantic_params.stage;
    let pending_changes = semantic_params.pending_changes;
    let stage_handle = semantic_params.stage_handle;
    let mut pending_activation = semantic_params.pending_activation;
    for crate::api::ViewportCommandWork {
        envelope, origin, ..
    } in inbox.drain_matching_qualified(|envelope| {
        matches!(
            envelope.command,
            ViewportCommand::RequestSceneChildren { .. }
                | ViewportCommand::SearchScene { .. }
                | ViewportCommand::SearchBim { .. }
                | ViewportCommand::RequestBimProperties
                | ViewportCommand::RequestBimPropertyProvenance { .. }
                | ViewportCommand::RequestHierarchyChildren { .. }
                | ViewportCommand::SearchHierarchy { .. }
                | ViewportCommand::SetBimClassificationRecipe { .. }
                | ViewportCommand::SetHierarchySource { .. }
        )
    }) {
        let request_id = envelope.request_id;
        if envelope.protocol_version != PROTOCOL_VERSION {
            reject_for_origin(
                &mut outbox,
                &origin,
                request_id,
                format!(
                    "unsupported protocol version {}; expected {}",
                    envelope.protocol_version, PROTOCOL_VERSION
                ),
            );
            continue;
        }

        use crate::viewport::navigation::interaction::{
            CommandAdmission, command_admission, requires_current_controller,
        };
        let _permit = if requires_current_controller(&envelope.command) {
            match authority.acquire(&origin) {
                Ok(permit) => Some(permit),
                Err(reason) => {
                    reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                    continue;
                }
            }
        } else {
            None
        };
        if requires_current_controller(&envelope.command)
            && envelope
                .stage_generation
                .is_some_and(|generation| generation != activation_generation)
        {
            reject_for_origin(
                &mut outbox,
                &origin,
                request_id,
                "Viewport action stage was superseded".to_owned(),
            );
            continue;
        }
        match command_admission(
            &envelope.command,
            tools
                .interaction
                .as_ref()
                .is_some_and(|state| state.owns_pointer()),
        ) {
            CommandAdmission::Allow => {}
            CommandAdmission::CancelTool => {
                crate::api::bridge::commands::import_reposition::cancel_active_import_reposition(
                    tools.import_reposition.as_deref_mut(),
                    tools.interaction.as_deref_mut(),
                    tools.input.as_deref(),
                    &mut tools.commands,
                );
                if let (Some(interaction), Some(section), Some(input)) = (
                    tools.interaction.as_deref_mut(),
                    tools.section_box.as_deref_mut(),
                    tools.input.as_deref(),
                ) {
                    interaction.end_current_tool(true, section, tools.crop.as_deref_mut(), input);
                }
            }
            CommandAdmission::Reject => {
                reject_for_origin(
                    &mut outbox,
                    &origin,
                    request_id,
                    "Query command conflicts with exclusive viewport tool".to_owned(),
                );
                continue;
            }
        }
        if let Some(candidate) = semantic_params.candidate.as_deref() {
            dispatch_candidate_query(
                candidate,
                envelope.command,
                request_id,
                &origin,
                &scene_query,
                &mut search_requests,
                &mut outbox,
                &mut counters,
            );
            continue;
        }
        match envelope.command {
            ViewportCommand::RequestSceneChildren {
                parent,
                page,
                page_size,
            } => {
                let children_page = if current_projection.source() == HierarchySource::Prim
                    && (current_projection.revision() > 0 || !scene_index.has_published_nodes())
                {
                    current_projection
                        .prim_children_page(parent.as_ref(), page, page_size)
                        .unwrap_or_else(|| {
                            scene_index.children_page(parent.as_ref(), page, page_size)
                        })
                } else {
                    scene_index.children_page(parent.as_ref(), page, page_size)
                };
                outbox.push(ViewportEventEnvelope::new(
                    Some(request_id),
                    ViewportEvent::SceneChildren {
                        page: children_page,
                    },
                ));
            }
            ViewportCommand::RequestHierarchyChildren {
                source,
                parent_id,
                page,
                page_size,
            } => {
                if source != current_projection.source() {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!("hierarchy provider {source:?} is not active"),
                    );
                    continue;
                }
                match current_projection.children_page(parent_id.as_ref(), page, page_size) {
                    Ok(page) => outbox.push(ViewportEventEnvelope::new(
                        Some(request_id),
                        ViewportEvent::HierarchyChildren { source, page },
                    )),
                    Err(error) => reject_for_origin(&mut outbox, &origin, request_id, error),
                }
            }
            ViewportCommand::SearchScene {
                query,
                offset,
                limit,
            } => {
                let query_text = query.clone();
                if current_projection.source() != HierarchySource::Prim {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "prim scene search provider is not active".to_owned(),
                    );
                    continue;
                }
                if scene_query.submit_search(
                    request_id.clone(),
                    origin.clone(),
                    query,
                    offset,
                    limit,
                    current_projection.snapshot(),
                    HierarchySource::Prim,
                    false,
                    activation_generation,
                ) {
                    // Search is a single latest-query projection in the
                    // viewport read model. Dropping older metadata here also
                    // makes worker-side query coalescing safe: superseded
                    // responses are ignored when they arrive.
                    search_requests.pending.clear();
                    search_requests.pending.insert(
                        request_id,
                        SceneSearchRequest {
                            origin: origin.clone(),
                            query: query_text,
                            offset,
                            submitted_at: Instant::now(),
                        },
                    );
                    if let Some(ref mut counters) = counters {
                        counters.query_requests += 1;
                    }
                } else {
                    if let Some(ref mut counters) = counters {
                        counters.query_failures += 1;
                    }
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "hierarchy search worker is unavailable".to_owned(),
                    );
                }
            }
            ViewportCommand::SearchHierarchy {
                source,
                query,
                offset,
                limit,
            } => {
                if source != current_projection.source() {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!("hierarchy provider {source:?} is not active"),
                    );
                    continue;
                }
                let query_text = query.clone();
                if scene_query.submit_search(
                    request_id.clone(),
                    origin.clone(),
                    query,
                    offset,
                    limit,
                    current_projection.snapshot(),
                    source,
                    true,
                    activation_generation,
                ) {
                    search_requests.pending.clear();
                    search_requests.pending.insert(
                        request_id,
                        SceneSearchRequest {
                            origin: origin.clone(),
                            query: query_text,
                            offset,
                            submitted_at: Instant::now(),
                        },
                    );
                    if let Some(ref mut counters) = counters {
                        counters.query_requests += 1;
                    }
                } else {
                    if let Some(ref mut counters) = counters {
                        counters.query_failures += 1;
                    }
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "hierarchy search worker is unavailable".to_owned(),
                    );
                }
            }
            ViewportCommand::SearchBim { query } => {
                bim_search::dispatch(
                    request_id,
                    &origin,
                    query,
                    semantic.as_ref().map(|state| &**state),
                    activation_generation,
                    &scene_query,
                    &mut search_requests,
                    &mut outbox,
                    &mut counters,
                );
            }
            ViewportCommand::RequestBimProperties => {
                if selection
                    .as_ref()
                    .is_none_or(|selection| selection.0.targets.is_empty())
                    || semantic.as_ref().is_none_or(|semantic| {
                        semantic.snapshot().is_none() || semantic.shared_bim_index().is_none()
                    })
                    || semantic_snapshot_is_stale(
                        stage.as_deref(),
                        pending_changes.as_deref(),
                        semantic.as_deref(),
                    )
                {
                    if let Some(pending) = pending_bim_properties.as_deref_mut() {
                        pending.replace(request_id, origin, activation_generation);
                    } else {
                        bim_properties::dispatch(
                            request_id,
                            &origin,
                            selection.as_deref(),
                            semantic.as_deref(),
                            semantic_diff.as_deref(),
                            Some(&scene_index),
                            &mut outbox,
                        );
                    }
                    continue;
                }
                if let Some(pending) = pending_bim_properties.as_deref_mut() {
                    let _ = pending.take_for(activation_generation);
                }
                bim_properties::dispatch(
                    request_id,
                    &origin,
                    selection.as_deref(),
                    semantic.as_deref(),
                    semantic_diff.as_deref(),
                    Some(&scene_index),
                    &mut outbox,
                );
            }
            ViewportCommand::RequestBimPropertyProvenance {
                target,
                property,
                history_head,
            } => {
                let Some(stage_handle) = stage_handle.as_deref() else {
                    bim_properties::emit_unavailable(
                        request_id,
                        target,
                        property,
                        history_head,
                        &mut outbox,
                    );
                    continue;
                };
                let Some(bim_provenance) = bim_provenance.as_deref() else {
                    bim_properties::emit_unavailable(
                        request_id,
                        target,
                        property,
                        history_head,
                        &mut outbox,
                    );
                    continue;
                };
                bim_properties::submit_provenance(
                    request_id,
                    &origin,
                    target,
                    property,
                    history_head,
                    semantic.as_deref(),
                    semantic_diff.as_deref(),
                    &stage_handle.path,
                    activation_generation,
                    &bim_provenance,
                    &mut outbox,
                );
            }
            ViewportCommand::SetHierarchySource {
                source,
                classification_recipe,
            } => {
                let Some(provider) = provider.as_deref_mut() else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "hierarchy provider state is unavailable".to_owned(),
                    );
                    continue;
                };
                let projection = match source {
                    HierarchySource::Prim => Ok((scene_index.prim_projection(), None)),
                    HierarchySource::BimClassification => match (
                        classification_recipe.as_ref(),
                        semantic.as_ref().and_then(|state| state.snapshot()),
                        semantic.as_ref().and_then(|state| state.shared_bim_index()),
                    ) {
                        (Some(recipe), Some(snapshot), Some(index)) => {
                            let revision = provider.peek_next_classification_revision();
                            crate::bim::BimReadService::with_index(snapshot, index)
                                .classification_projection_with_revision(recipe, revision)
                                .map(|projection| {
                                    (
                                        projection,
                                        Some((
                                            ClassificationProjectionKey {
                                                snapshot_id: snapshot.snapshot_id.clone(),
                                                recipe: recipe.clone(),
                                                scene_revision: scene_index.revision(),
                                            },
                                            revision,
                                        )),
                                    )
                                })
                                .map_err(|error| error.to_string())
                        }
                        _ => Err(
                            "BIM classification recipe or semantic snapshot is unavailable"
                                .to_owned(),
                        ),
                    },
                };
                match projection {
                    Ok((mut projection, installed_classification)) => {
                        refresh_projection_visibility(&mut projection, &scene_index);
                        *current_projection = projection;
                        provider.set(source, classification_recipe.clone());
                        if let Some((key, revision)) = installed_classification {
                            let allocated = provider.next_classification_revision();
                            debug_assert_eq!(allocated, revision);
                            provider.set_installed_classification(key, allocated);
                        }
                        if let Some(pending) = pending_activation.as_deref_mut() {
                            pending.desired_provider = source;
                            if classification_recipe.is_some() {
                                pending.classification_recipe = classification_recipe.clone();
                            }
                        }
                    }
                    Err(error) => reject_for_origin(&mut outbox, &origin, request_id, error),
                }
            }
            ViewportCommand::SetBimClassificationRecipe { recipe } => {
                if let Some(bim_classification) = bim_classification.as_deref_mut() {
                    bim_classification.set(recipe);
                    if let Some(pending) = pending_activation.as_deref_mut() {
                        pending.classification_recipe = bim_classification.recipe().cloned();
                    }
                } else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "BIM classification presentation is unavailable".to_owned(),
                    );
                }
            }
            _ => unreachable!("scene query inbox only contains query commands"),
        }
    }
}
