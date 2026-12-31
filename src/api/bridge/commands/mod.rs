use super::editor::{EditorTransformSync, apply_editor_command};
use super::helpers::{
    emit_classification_field_catalogue, emit_presentation_changed, emit_snapshot,
    emit_viewer_settings_changed, reject_for_origin,
};
use crate::api::{
    ViewportCommandInbox, ViewportCommandWork, ViewportEventOutbox, ViewportTreeCommand,
};
use crate::bim::BimClassificationFieldCatalogueState;
use crate::viewport::navigation::input::ViewerInteractionGate;
use crate::viewport::navigation::interaction::{ControllerAuthority, requires_current_controller};
use crate::viewport::rendering::residency::EditPayloadPins;
use crate::viewport::rendering::sampling::{
    ActiveUpscaler, SamplingCapabilities, SamplingSelectionError, choose_upscaler,
};
use bevy::prelude::*;
use viewport_protocol::{PROTOCOL_VERSION, ViewportCommand};
mod cadence;
mod camera;
pub(in crate::api::bridge) mod import_reposition;
mod interaction;
mod presentation;
mod selection;
mod selection_dispatch;
mod state;
mod timeline;
mod variants;
pub(super) use cadence::apply_pending_renderer_cadence;
use state::ApplyViewportCommandState;

pub(in crate::api::bridge) const VIEWER_BINDING_PENDING: &str =
    "Viewer interaction is unavailable while native instance dependencies are binding";

pub(super) fn reject_locked_viewport_commands(
    mut inbox: ResMut<ViewportCommandInbox>,
    mut outbox: ResMut<ViewportEventOutbox>,
    gate: ViewerInteractionGate,
    candidate: Option<Res<crate::viewport::stage::CandidateReadModel>>,
) {
    if !gate.locked() {
        return;
    }
    inbox.retain(
        |ViewportCommandWork {
             envelope, origin, ..
         }| {
            let permitted = envelope.protocol_version != PROTOCOL_VERSION
                || (candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate.cached_playback_ready())
                    && matches!(
                        &envelope.command,
                        ViewportCommand::SetPlayback { .. } | ViewportCommand::Seek { .. }
                    ))
                || matches!(
                    envelope.command,
                    ViewportCommand::RequestSnapshot | ViewportCommand::Interaction {
                        request:
                            viewport_protocol::viewport::interaction::InteractionRequest::Subscribe
                    }
                        | ViewportCommand::RequestBimClassificationFieldCatalogue { .. }
                        | ViewportCommand::RequestSceneChildren { .. }
                        | ViewportCommand::SearchScene { .. }
                        | ViewportCommand::SearchBim { .. }
                        | ViewportCommand::RequestBimProperties
                        | ViewportCommand::RequestBimPropertyProvenance { .. }
                        | ViewportCommand::RequestHierarchyChildren { .. }
                        | ViewportCommand::SearchHierarchy { .. }
                        | ViewportCommand::SetHierarchySource { .. }
                        | ViewportCommand::SetBimClassificationRecipe { .. }
                        | ViewportCommand::SelectTarget { .. }
                        | ViewportCommand::ReplaceSelection { .. }
                        | ViewportCommand::AddSelectionTarget { .. }
                        | ViewportCommand::AddSelectionTargets { .. }
                        | ViewportCommand::RemoveSelectionTarget { .. }
                        | ViewportCommand::RemoveSelectionTargets { .. }
                        | ViewportCommand::ClearSelection
                        | ViewportCommand::SetSubtreeVisibility { .. }
                        | ViewportCommand::SetHierarchyNodeVisibility { .. }
                        | ViewportCommand::ReloadSession
                );
            if !permitted {
                let reason = if gate.transition() {
                    "Viewer interaction is unavailable while the Project scene is activating"
                } else {
                    VIEWER_BINDING_PENDING
                };
                reject_for_origin(
                    &mut outbox,
                    origin,
                    envelope.request_id.clone(),
                    reason.to_owned(),
                );
            }
            permitted
        },
    );
}

pub(super) fn apply_viewport_commands(
    mut inbox: ResMut<ViewportCommandInbox>,
    mut outbox: ResMut<ViewportEventOutbox>,
    mut access: ParamSet<(
        ApplyViewportCommandState<'_, '_>,
        crate::viewport::navigation::selection::rectangle_transaction::RectangleCommandValidation<
            '_,
            '_,
        >,
    )>,
    authority: ControllerAuthority,
) {
    while let Some((
        ViewportCommandWork {
            mut envelope,
            origin,
            group,
            ..
        },
        qualification,
    )) = inbox.pop_for_execution()
    {
        let request_id = envelope.request_id.clone();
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
        // Before token consumption, direct lease admission, cancellation or invalidation.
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
        let qualification = match qualification {
            Ok(proof) => proof,
            Err(reason) => {
                reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                continue;
            }
        };
        if let Some(proof) = qualification.as_ref()
            && let Err(reason) = access.p1().validate(proof)
        {
            reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
            continue;
        }
        if let Some((_, proof)) = group.as_ref()
            && let Err(reason) = access.p1().validate_group(proof)
        {
            reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
            continue;
        }
        let needs_source_frame = matches!(
            &envelope.command,
            ViewportCommand::Interaction {
                request: viewport_protocol::viewport::interaction::InteractionRequest::Invoke {
                    action_id,
                    context_id: Some(_),
                    ..
                }
            } if matches!(action_id.as_str(), "surface.align" | "context.frame" | "section.enable")
        );
        let source_frame = if needs_source_frame {
            access.p1().current_surface_frame()
        } else {
            None
        };
        let mut state = access.p0();
        if (qualification.is_some() || group.is_some())
            && (state.candidate.is_some()
                || !state.spawned.0
                || state.timeline_interaction.locked()
                || state.reload.requested)
        {
            reject_for_origin(
                &mut outbox,
                &origin,
                request_id,
                "Selection canonical activation changed before execution".to_owned(),
            );
            continue;
        }
        let active_generation = state.configuration.p0().activation_generation;
        let qualified_generation = state
            .candidate
            .as_ref()
            .map_or(active_generation, |candidate| {
                candidate.info.activation_generation
            });
        if requires_current_controller(&envelope.command)
            && !matches!(&envelope.command, ViewportCommand::Interaction { .. })
            && envelope
                .stage_generation
                .is_some_and(|generation| generation != qualified_generation)
        {
            reject_for_origin(
                &mut outbox,
                &origin,
                request_id,
                "Viewport action stage was superseded".to_owned(),
            );
            continue;
        }
        if let ViewportCommand::Interaction { request } = &envelope.command {
            if matches!(
                request,
                viewport_protocol::viewport::interaction::InteractionRequest::Subscribe
            ) {
                camera::retire_session_camera(
                    envelope.source_session.as_ref(),
                    &mut state,
                    &mut outbox,
                );
            }
            let Some(permit) = _permit.as_ref() else {
                reject_for_origin(
                    &mut outbox,
                    &origin,
                    request_id,
                    "Interaction authority unavailable".to_owned(),
                );
                continue;
            };
            match interaction::resolve_request(
                request,
                &origin,
                &request_id,
                source_frame.as_ref(),
                &mut state,
                &mut outbox,
                permit,
            ) {
                Ok(Some(command)) => envelope.command = command,
                Ok(None) => continue,
                Err(reason) => {
                    reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                    continue;
                }
            }
        }
        if let Err(reason) = interaction::admit_direct(&envelope.command, &mut state) {
            reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
            continue;
        }
        if matches!(
            &envelope.command,
            ViewportCommand::SetCameraSource { .. }
                | ViewportCommand::SetStandardView { .. }
                | ViewportCommand::SetCameraProjection { .. }
                | ViewportCommand::FocusTarget { .. }
                | ViewportCommand::ReloadSession
                | ViewportCommand::Seek { .. }
                | ViewportCommand::SetPlayback { .. }
                | ViewportCommand::SetSectionBox { .. }
                | ViewportCommand::SetSubtreeVisibility { .. }
                | ViewportCommand::SetHierarchyNodeVisibility { .. }
                | ViewportCommand::SetHierarchySource { .. }
                | ViewportCommand::SetBimClassificationRecipe { .. }
        ) {
            if let Some(interaction) = state.interaction.as_deref_mut() {
                interaction.invalidate();
            }
        }
        if let Some(candidate) = state.candidate.as_deref_mut() {
            let cached_playback_current = candidate.cached_playback_ready()
                && envelope.stage_generation == Some(candidate.info.activation_generation)
                && state.timeline_interaction.owns_activation(origin.session());
            match &envelope.command {
                ViewportCommand::RequestSnapshot => {
                    emit_snapshot(
                        &mut outbox,
                        request_id,
                        &candidate.info,
                        &crate::viewport::stage::Spawned(false),
                        &candidate.selection.0,
                        candidate.selection.revision(),
                        &state.viewer_settings.0,
                        &candidate.index,
                        candidate
                            .index
                            .logical_hierarchy_available()
                            .then_some(&candidate.projection),
                        &state.camera_mount,
                        &state.camera_orientation.latest,
                        &candidate.timeline_clock(),
                        &state.toggles,
                        &state.tuning,
                        false,
                        &viewport_protocol::EditorStateReadModel::default(),
                        None,
                    );
                }
                ViewportCommand::SetPlayback { playing } if cached_playback_current => {
                    if let Some(clock) = candidate.cached_clock_mut() {
                        timeline::set_playback(request_id, &origin, *playing, &mut outbox, clock);
                    }
                }
                ViewportCommand::Seek { seconds } if cached_playback_current => {
                    if let Some(clock) = candidate.cached_clock_mut() {
                        timeline::seek(request_id, &origin, *seconds, &mut outbox, clock);
                    }
                }
                command if candidate_selection_allowed(command, candidate) => {
                    let _ = selection_dispatch::apply_selection_command(
                        envelope.command,
                        request_id,
                        &origin,
                        &mut outbox,
                        &mut candidate.selected_prim,
                        &mut candidate.selection,
                        &candidate.index,
                    );
                }
                _ => reject_for_origin(
                    &mut outbox,
                    &origin,
                    request_id,
                    "Candidate presentation is read-only until canonical activation".to_owned(),
                ),
            }
            continue;
        }
        if let ViewportCommand::SelectHierarchyGroup { intent } = &envelope.command {
            // Tree clicks use logical authority, independent of camera and
            // rectangle geometry readiness. No candidate-stage or stale
            // provider operation is translated to physical selection.
            if state.candidate.is_some()
                || !state.spawned.0
                || state.timeline_interaction.locked()
                || state.reload.requested
            {
                reject_for_origin(
                    &mut outbox,
                    &origin,
                    request_id,
                    "Hierarchy group selection is unavailable during activation".to_owned(),
                );
                continue;
            }
            let mut intent = intent.clone();
            if intent.frame && intent.selection_revision != state.selected_targets.revision() {
                let selection_revision = state.selected_targets.revision();
                let scene_revision = state.scene_index.revision();
                if state.tree_commands.consume_group_click(
                    &origin,
                    &intent,
                    active_generation,
                    scene_revision,
                    selection_revision,
                ) {
                    intent.selection_revision = selection_revision;
                } else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Hierarchy focus click receipt is stale or unavailable".to_owned(),
                    );
                    continue;
                }
            }
            match selection_dispatch::resolve_group_command(
                &intent,
                state.current_projection.as_deref(),
                &state.scene_index,
                &state.selected_targets,
            ) {
                Ok(command) if intent.frame => {
                    let ViewportCommand::ReplaceSelection { targets, primary } = &command else {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            "Invalid hierarchy framing operation".to_owned(),
                        );
                        continue;
                    };
                    let expected_targets = targets.clone();
                    let expected_primary = primary.clone();
                    let mut proof = intent.clone();
                    let mut selection_accepted = true;
                    if state.selected_targets.0.targets != expected_targets
                        || state.selected_targets.0.primary != expected_primary
                    {
                        let before = state.selected_targets.revision();
                        selection_accepted = matches!(
                            selection_dispatch::apply_selection_command(
                                command,
                                request_id.clone(),
                                &origin,
                                &mut outbox,
                                &mut state.selected_prim,
                                &mut state.selected_targets,
                                &state.scene_index,
                            ),
                            selection_dispatch::SelectionDispatchOutcome::Handled {
                                accepted: true
                            }
                        );
                        if state.selected_targets.revision() == before {
                            if selection_accepted {
                                clear_historical_selection_if_active(
                                    state.comparison_presentation.as_deref_mut(),
                                    &mut outbox,
                                );
                            }
                            continue;
                        }
                    }
                    if selection_accepted {
                        clear_historical_selection_if_active(
                            state.comparison_presentation.as_deref_mut(),
                            &mut outbox,
                        );
                    }
                    // The owner must have confirmed the complete selection,
                    // not merely accepted a command envelope.
                    if state.selected_targets.0.targets != expected_targets
                        || state.selected_targets.0.primary != expected_primary
                    {
                        continue;
                    }
                    let Some(target) = state.selected_targets.0.primary.clone() else {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            "Confirmed hierarchy group has no primary target".to_owned(),
                        );
                        continue;
                    };
                    proof.selection_revision = state.selected_targets.revision();
                    let scene_revision = state.scene_index.revision();
                    state.queue_tree_command(
                        ViewportTreeCommand::FocusGroup {
                            request_id,
                            target,
                            intent: proof,
                            scene_revision,
                            generation: 0,
                        },
                        origin,
                        active_generation,
                        &mut outbox,
                    );
                    continue;
                }
                Ok(command) if !intent.additive => {
                    let ViewportCommand::ReplaceSelection { targets, primary } = &command else {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            "Invalid hierarchy selection operation".to_owned(),
                        );
                        continue;
                    };
                    let expected_targets = targets.clone();
                    let expected_primary = primary.clone();
                    let before = state.selected_targets.revision();
                    if matches!(
                        selection_dispatch::apply_selection_command(
                            command,
                            request_id,
                            &origin,
                            &mut outbox,
                            &mut state.selected_prim,
                            &mut state.selected_targets,
                            &state.scene_index,
                        ),
                        selection_dispatch::SelectionDispatchOutcome::Handled { accepted: true }
                    ) {
                        clear_historical_selection_if_active(
                            state.comparison_presentation.as_deref_mut(),
                            &mut outbox,
                        );
                    }
                    let selection_revision = state.selected_targets.revision();
                    let scene_revision = state.scene_index.revision();
                    if intent.mode == viewport_protocol::HierarchyGroupSelectionMode::All
                        && before.checked_add(1) == Some(selection_revision)
                        && state.selected_targets.0.targets == expected_targets
                        && state.selected_targets.0.primary == expected_primary
                    {
                        state.tree_commands.remember_group_click(
                            origin.clone(),
                            intent,
                            active_generation,
                            scene_revision,
                            selection_revision,
                        );
                    }
                    if let Some(prior) = state
                        .tree_commands
                        .cancel_focus_if_stale(selection_revision, scene_revision)
                        && prior.origin != origin
                    {
                        reject_for_origin(
                            &mut outbox,
                            &prior.origin,
                            prior.command.request_id().clone(),
                            "Focus request was superseded by selection from another command origin"
                                .to_owned(),
                        );
                    }
                    continue;
                }
                Ok(command) => envelope.command = command,
                Err(reason) => {
                    reject_for_origin(&mut outbox, &origin, request_id, reason);
                    continue;
                }
            }
        }
        let (command, request_id) = match import_reposition::try_apply_import_reposition_command(
            envelope.command,
            request_id,
            &origin,
            &mut outbox,
            &mut state,
        ) {
            Ok(()) => continue,
            Err(unhandled) => unhandled,
        };
        let (command, request_id) = match selection_dispatch::apply_selection_command(
            command,
            request_id,
            &origin,
            &mut outbox,
            &mut state.selected_prim,
            &mut state.selected_targets,
            &state.scene_index,
        ) {
            selection_dispatch::SelectionDispatchOutcome::Handled { accepted } => {
                if accepted {
                    clear_historical_selection_if_active(
                        state.comparison_presentation.as_deref_mut(),
                        &mut outbox,
                    );
                }
                let selection_revision = state.selected_targets.revision();
                let scene_revision = state.scene_index.revision();
                if let Some(prior) = state
                    .tree_commands
                    .cancel_focus_if_stale(selection_revision, scene_revision)
                    && prior.origin != origin
                {
                    reject_for_origin(
                        &mut outbox,
                        &prior.origin,
                        prior.command.request_id().clone(),
                        "Focus request was superseded by selection from another command origin"
                            .to_owned(),
                    );
                }
                continue;
            }
            selection_dispatch::SelectionDispatchOutcome::Unhandled(command, request_id) => {
                (command, request_id)
            }
        };
        match command {
            ViewportCommand::RequestSnapshot => {
                emit_snapshot(
                    &mut outbox,
                    request_id.clone(),
                    &state.configuration.p0(),
                    &state.spawned,
                    &state.selected_targets.0,
                    state.selected_targets.revision(),
                    &state.viewer_settings.0,
                    &state.scene_index,
                    state.current_projection.as_deref(),
                    &state.camera_mount,
                    &state.camera_orientation.latest,
                    &state.clock,
                    &state.toggles,
                    &state.tuning,
                    state.physics.0,
                    &state.histories.state(),
                    state
                        .comparison_presentation
                        .as_deref()
                        .filter(|comparison| comparison.is_active())
                        .map(
                            crate::comparison::presentation::ComparisonPresentationState::read_model,
                        ),
                );
                emit_classification_field_catalogue(
                    &mut outbox,
                    request_id,
                    state.bim_field_catalogue.as_deref(),
                );
            }
            ViewportCommand::RequestBimClassificationFieldCatalogue { known_revision: _ } => {
                if state
                    .bim_field_catalogue
                    .as_deref()
                    .is_some_and(BimClassificationFieldCatalogueState::is_ready)
                {
                    emit_classification_field_catalogue(
                        &mut outbox,
                        request_id,
                        state.bim_field_catalogue.as_deref(),
                    );
                } else if let Some(pending) = state.pending_bim_catalogue.as_deref_mut() {
                    pending.replace(request_id, origin, active_generation);
                }
            }
            ViewportCommand::RequestSceneChildren { .. }
            | ViewportCommand::SearchScene { .. }
            | ViewportCommand::SearchBim { .. }
            | ViewportCommand::RequestBimProperties
            | ViewportCommand::RequestBimPropertyProvenance { .. }
            | ViewportCommand::RequestHierarchyChildren { .. }
            | ViewportCommand::SearchHierarchy { .. }
            | ViewportCommand::SetBimClassificationRecipe { .. }
            | ViewportCommand::SetHierarchySource { .. } => {
                reject_for_origin(
                    &mut outbox,
                    &origin,
                    request_id,
                    "scene query command was not dispatched".to_owned(),
                );
            }
            ViewportCommand::ReloadSession => {
                state.reload.requested = true;
                emit_snapshot(
                    &mut outbox,
                    request_id.clone(),
                    &state.configuration.p0(),
                    &state.spawned,
                    &state.selected_targets.0,
                    state.selected_targets.revision(),
                    &state.viewer_settings.0,
                    &state.scene_index,
                    state.current_projection.as_deref(),
                    &state.camera_mount,
                    &state.camera_orientation.latest,
                    &state.clock,
                    &state.toggles,
                    &state.tuning,
                    state.physics.0,
                    &state.histories.state(),
                    state
                        .comparison_presentation
                        .as_deref()
                        .filter(|comparison| comparison.is_active())
                        .map(
                            crate::comparison::presentation::ComparisonPresentationState::read_model,
                        ),
                );
                emit_classification_field_catalogue(
                    &mut outbox,
                    request_id,
                    state.bim_field_catalogue.as_deref(),
                );
            }
            ViewportCommand::FocusTarget { target, mode } => {
                state.queue_focus(
                    request_id,
                    target,
                    mode,
                    origin,
                    active_generation,
                    &mut outbox,
                );
            }
            ViewportCommand::SetCameraProjection {
                expected,
                projection,
            } => {
                if !state.spawned.0
                    || envelope.stage_generation.is_some_and(|generation| {
                        generation != state.configuration.p0().activation_generation
                    })
                {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Projection switch requires the current active stage".to_owned(),
                    );
                    continue;
                }
                camera::set_camera_projection(
                    request_id,
                    expected,
                    projection,
                    &origin,
                    &mut outbox,
                    &mut state,
                );
            }
            ViewportCommand::SetSubtreeVisibility { target, visible } => {
                state.queue_tree_command(
                    ViewportTreeCommand::SetSubtreeVisibility {
                        request_id,
                        target,
                        visible,
                    },
                    origin,
                    active_generation,
                    &mut outbox,
                );
            }
            ViewportCommand::SetHierarchyNodeVisibility {
                source,
                node_id,
                visible,
            } => {
                state.queue_tree_command(
                    ViewportTreeCommand::SetHierarchyNodeVisibility {
                        request_id,
                        source,
                        node_id,
                        visible,
                    },
                    origin,
                    active_generation,
                    &mut outbox,
                );
            }
            ViewportCommand::SetVariantSelection {
                prim_path,
                set_name,
                option,
            } => {
                variants::set_variant_selection(
                    request_id,
                    &origin,
                    prim_path,
                    set_name,
                    option,
                    &mut outbox,
                    &mut state,
                );
            }
            ViewportCommand::ResetVariantSelection {
                prim_path,
                set_name,
            } => {
                state
                    .tuning
                    .variants
                    .remove(&(prim_path.clone(), set_name.clone()));
                emit_snapshot(
                    &mut outbox,
                    request_id,
                    &state.configuration.p0(),
                    &state.spawned,
                    &state.selected_targets.0,
                    state.selected_targets.revision(),
                    &state.viewer_settings.0,
                    &state.scene_index,
                    state.current_projection.as_deref(),
                    &state.camera_mount,
                    &state.camera_orientation.latest,
                    &state.clock,
                    &state.toggles,
                    &state.tuning,
                    state.physics.0,
                    &state.histories.state(),
                    state
                        .comparison_presentation
                        .as_deref()
                        .filter(|comparison| comparison.is_active())
                        .map(
                            crate::comparison::presentation::ComparisonPresentationState::read_model,
                        ),
                );
            }
            ViewportCommand::SetCameraSource { source } => {
                if let Err(reason) = camera::prepare_camera_source_change(
                    &source,
                    envelope.source_session.as_ref(),
                    &mut state,
                    &mut outbox,
                ) {
                    reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                    continue;
                }
                camera::set_camera_source(
                    request_id,
                    source,
                    &mut outbox,
                    &mut state.camera_mount,
                    &mut state.fly_to,
                );
            }
            ViewportCommand::SetStandardView { view } => {
                if let Err(reason) = camera::prepare_camera_source_change(
                    &viewport_protocol::CameraSource::Arcball,
                    envelope.source_session.as_ref(),
                    &mut state,
                    &mut outbox,
                ) {
                    reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                    continue;
                }
                camera::set_standard_view(
                    request_id,
                    &origin,
                    view,
                    &mut outbox,
                    &mut state.camera_mount,
                    &mut state.fly_to,
                    &state.camera_access.p2(),
                );
            }
            ViewportCommand::SetPlayback { .. } | ViewportCommand::Seek { .. }
                if !state.timeline_is_current()
                    || envelope.stage_generation.is_some_and(|generation| {
                        state.configuration.p0().activation_generation != generation
                    }) =>
            {
                reject_for_origin(
                    &mut outbox,
                    &origin,
                    request_id,
                    "playback requires the current stage".to_owned(),
                );
            }
            ViewportCommand::SetPlayback { playing } => {
                timeline::set_playback(request_id, &origin, playing, &mut outbox, &mut state.clock);
            }
            ViewportCommand::Seek { seconds } => {
                timeline::seek(request_id, &origin, seconds, &mut outbox, &mut state.clock);
            }
            ViewportCommand::SetOverlay { overlay, enabled } => {
                presentation::set_overlay_command(
                    request_id,
                    overlay,
                    enabled,
                    &mut outbox,
                    &mut state.toggles,
                    &state.tuning,
                );
            }
            ViewportCommand::SetGroundGridOrigin { origin } => {
                presentation::set_grid_origin(
                    request_id,
                    origin,
                    &mut outbox,
                    &mut state.toggles,
                    &state.tuning,
                );
            }
            ViewportCommand::SetRendererConfiguration { configuration } => {
                if let Err(error) = configuration.validate() {
                    reject_for_origin(&mut outbox, &origin, request_id, error.to_string());
                    continue;
                }
                if configuration.render_mode == viewport_protocol::RenderMode::RayTraced
                    && !state
                        .solari
                        .as_ref()
                        .is_some_and(|capability| capability.supported())
                {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "ray traced rendering is unsupported by the active Solari capability"
                            .to_owned(),
                    );
                    continue;
                }
                let fps_change_pending = if let Some(cadence) =
                    state.configuration.p1().as_deref_mut()
                {
                    let pending =
                        cadence.request_local(configuration.preferred_fps, request_id.clone());
                    state.toggles.renderer = configuration;
                    state.toggles.renderer.preferred_fps = cadence.effective_renderer_target_fps();
                    pending
                } else {
                    state.toggles.renderer = configuration;
                    false
                };
                if !fps_change_pending {
                    emit_presentation_changed(
                        &mut outbox,
                        request_id,
                        &state.toggles,
                        &state.tuning,
                    );
                }
            }
            ViewportCommand::SetEnvironmentSettings { settings } => {
                if state.viewer_settings.0.environment != settings {
                    state.viewer_settings.0.environment = settings;
                }
                emit_viewer_settings_changed(&mut outbox, request_id, &state.viewer_settings.0);
            }
            ViewportCommand::SetSamplingPreference { preference } => {
                // FSR remains vocabulary-only; On selects DLSS or rejects.
                let capabilities = SamplingCapabilities::new(state.dlss.supported(), false);
                let active = match choose_upscaler(preference.enabled, capabilities) {
                    Ok(active) => active,
                    Err(SamplingSelectionError::NoProviderAvailable) => {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            "sampling is unsupported by the active renderer providers".to_owned(),
                        );
                        continue;
                    }
                };
                state.sampling.apply(preference.enabled, active);
                state.dlss_camera.enabled = active == ActiveUpscaler::Dlss;
                state
                    .viewer_settings
                    .set_sampling(preference.enabled, active.provider());
                emit_viewer_settings_changed(&mut outbox, request_id, &state.viewer_settings.0);
            }
            ViewportCommand::SetSelectionPresentationSettings { settings } => {
                state.viewer_settings.0.selection = settings;
                emit_viewer_settings_changed(&mut outbox, request_id, &state.viewer_settings.0);
            }
            ViewportCommand::SetClassificationColorPlan { intent } => {
                let Some(plan) = state.classification_color_plan.as_deref_mut() else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "classification color presentation is unavailable".to_owned(),
                    );
                    continue;
                };
                if let Err(error) = plan.accept_intent(intent) {
                    reject_for_origin(&mut outbox, &origin, request_id, error.to_owned());
                }
            }
            ViewportCommand::SetComparisonPresentation { intent } => {
                if let Some(intent_ref) = &intent
                    && let Err(error) = intent_ref.validate()
                {
                    reject_for_origin(&mut outbox, &origin, request_id, error.to_string());
                    continue;
                }
                let Some(comparison) = state.comparison_presentation.as_deref_mut() else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Comparison presentation is unavailable.".to_owned(),
                    );
                    continue;
                };
                let project_root = state
                    .active_project_cache
                    .as_deref()
                    .map(|cache| cache.project_root.as_path())
                    .or_else(|| {
                        state
                            .recovery_settings
                            .as_deref()
                            .map(|settings| settings.project_root.as_path())
                    });
                let stage_relative_path = project_root.and_then(|root| {
                    state
                        .stage_handle
                        .as_deref()
                        .and_then(|handle| handle.path.strip_prefix(root).ok())
                        .map(std::path::Path::to_path_buf)
                });
                // Translucent comparison ghosts use rasterized AlphaMode::Blend
                // meshes without Solari ray-traced material support; ray-traced
                // projection is suspended cleanly while comparison is active.
                let solari_supported = false;
                let packed_route_active = state
                    .gpu_instancing
                    .as_deref()
                    .is_some_and(|instancing| instancing.enabled);
                let read_model = comparison.accept_intent(
                    intent,
                    active_generation,
                    project_root,
                    stage_relative_path,
                    solari_supported,
                    packed_route_active,
                    state.comparison_acquisition.as_deref(),
                );
                outbox.push(viewport_protocol::ViewportEventEnvelope::new(
                    Some(request_id),
                    viewport_protocol::ViewportEvent::ComparisonPresentationChanged {
                        state: read_model,
                    },
                ));
            }
            ViewportCommand::SelectHistoricalOccurrence {
                occurrence_key,
                side,
            } => {
                let validation = ViewportCommand::SelectHistoricalOccurrence {
                    occurrence_key: occurrence_key.clone(),
                    side,
                }
                .validate();
                if let Err(error) = validation {
                    reject_for_origin(&mut outbox, &origin, request_id, error.to_string());
                    continue;
                }
                let Some(comparison) = state.comparison_presentation.as_deref_mut() else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Comparison presentation is unavailable.".to_owned(),
                    );
                    continue;
                };
                match comparison.select_historical_occurrence(
                    occurrence_key,
                    side,
                    &state.scene_index,
                ) {
                    Ok(read_model) => {
                        outbox.push(viewport_protocol::ViewportEventEnvelope::new(
                            Some(request_id),
                            viewport_protocol::ViewportEvent::ComparisonPresentationChanged {
                                state: read_model,
                            },
                        ));
                    }
                    Err(reason) => {
                        reject_for_origin(&mut outbox, &origin, request_id, reason);
                    }
                }
            }
            ViewportCommand::SetSectionBox { enabled } => {
                if !enabled {
                    let view = state.camera_access.p0();
                    if let (Some(interaction), Some(section), Some(input)) = (
                        state.interaction.as_deref_mut(),
                        state.section_box.as_deref_mut(),
                        view.input.as_deref(),
                    ) {
                        interaction.end_current_tool(
                            true,
                            section,
                            state.crop.as_deref_mut(),
                            input,
                        );
                    }
                }
                state.viewer_settings.set_section_box_enabled(enabled);
                emit_viewer_settings_changed(&mut outbox, request_id, &state.viewer_settings.0);
            }
            ViewportCommand::SetPrimMarkerBias { bias } => {
                presentation::set_prim_marker_bias(
                    request_id,
                    bias,
                    &mut outbox,
                    &mut state.toggles,
                    &state.tuning,
                );
            }
            ViewportCommand::SetLightIntensity { scale } => {
                presentation::set_light_intensity(
                    request_id,
                    scale,
                    &mut outbox,
                    &mut state.toggles,
                    &state.tuning,
                );
            }
            ViewportCommand::SetCurveTuning { tuning: next } => {
                presentation::set_curve_tuning(
                    request_id,
                    next,
                    &mut outbox,
                    &mut state.toggles,
                    &mut state.tuning,
                );
            }
            ViewportCommand::SetPhysicsRunning { running } => {
                presentation::set_physics(request_id, running, &mut outbox, &mut state.physics);
            }
            command => {
                let edit_intent = EditPayloadPins::command_intent(&command);
                let prior = state
                    .stage
                    .as_deref()
                    .map(usd_bevy::LiveStage::authoring_generation);
                apply_editor_command(
                    command,
                    request_id,
                    &mut outbox,
                    &mut state.histories,
                    &mut state.runtime_mutations,
                    state
                        .semantic
                        .as_ref()
                        .and_then(|semantic| semantic.snapshot()),
                    state.stage.as_deref(),
                    state
                        .stage_handle
                        .as_ref()
                        .map(|handle| handle.path.as_path()),
                    state.active_project_cache.as_deref(),
                    state.scene_cache_owner.as_deref(),
                    &state.cache_warm,
                    &state.selected_targets,
                    EditorTransformSync {
                        commands: &mut state.commands,
                        scene_index: &state.scene_index,
                        prim_entities: state.prim_entities.as_deref(),
                        path_store: state.path_store.as_deref(),
                        stage_time: state.stage_time.as_deref(),
                    },
                );
                // Capture the post-command revision/Stage identity. This is a
                // transient visual admission pin, never another USD writer.
                if let (Some(stage), Some(intent), Some(pins)) = (
                    state.stage.as_deref(),
                    edit_intent,
                    state.edit_pins.as_deref_mut(),
                ) && prior != Some(stage.authoring_generation())
                {
                    pins.record(stage.stage_identity(), intent);
                }
            }
        }
    }
}

fn clear_historical_selection_if_active(
    comparison: Option<&mut crate::comparison::presentation::ComparisonPresentationState>,
    outbox: &mut ViewportEventOutbox,
) {
    if let Some(read_model) =
        comparison.and_then(|comparison| comparison.clear_historical_selection())
    {
        outbox.push(viewport_protocol::ViewportEventEnvelope::new(
            None,
            viewport_protocol::ViewportEvent::ComparisonPresentationChanged { state: read_model },
        ));
    }
}

fn candidate_selection_allowed(
    command: &ViewportCommand,
    candidate: &crate::viewport::stage::CandidateReadModel,
) -> bool {
    let contains = |anchor: &viewport_protocol::SceneAnchor| candidate.contains_anchor(anchor);
    match command {
        ViewportCommand::SelectTarget { target } => target.as_ref().is_none_or(contains),
        ViewportCommand::ReplaceSelection { targets, primary }
        | ViewportCommand::AddSelectionTargets { targets, primary } => {
            targets.iter().all(contains) && primary.as_ref().is_none_or(contains)
        }
        ViewportCommand::AddSelectionTarget { target, .. } => contains(target),
        ViewportCommand::RemoveSelectionTarget { target } => contains(target),
        ViewportCommand::RemoveSelectionTargets { targets } => targets.iter().all(contains),
        ViewportCommand::ClearSelection => true,
        _ => false,
    }
}
