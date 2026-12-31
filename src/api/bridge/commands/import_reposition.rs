//! Authoritative command handling for rigid imported-model repositioning.

use bevy::prelude::*;
use viewport_protocol::{
    EditorOperation, HierarchySource, ImportRepositionPivotMode, ImportRepositionSubMode,
    ViewportCommand,
};

use super::super::editor::boundary::validate_import_reposition_target;
use super::super::helpers::{emit_editor_completed, reject_for_origin};
use super::super::state::EditorHistoryDomain;
use super::selection_dispatch;
use super::state::ApplyViewportCommandState;
use crate::api::{CommandOrigin, ViewportEventOutbox};
use crate::viewport::navigation::import_reposition::{
    ImportRepositionSession, ImportRepositionState, SavedPreviewTransform, apply_preview_to_entity,
    restore_preview_entity,
};
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::interaction::InteractionState;

/// Cancel any active imported-model repositioning session cleanly, restoring
/// exact session-start Bevy transform components without authoring USD.
pub(in crate::api::bridge) fn cancel_active_import_reposition(
    reposition: Option<&mut ImportRepositionState>,
    interaction: Option<&mut InteractionState>,
    input: Option<&ViewportNavigationInput>,
    commands: &mut Commands,
) -> bool {
    let mut cancelled = false;
    if let Some(reposition) = reposition
        && let Some((_, preview_entity, saved_preview)) = reposition.take_session()
    {
        cancelled = true;
        if let (Some(entity), Some(saved)) = (preview_entity, saved_preview) {
            restore_preview_entity(commands, entity, saved);
        }
    }
    if let Some(interaction) = interaction
        && interaction.import_reposition_active()
    {
        cancelled = true;
        interaction.end_import_reposition(input);
    }
    cancelled
}

pub(super) fn try_apply_import_reposition_command(
    command: ViewportCommand,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) -> Result<(), (ViewportCommand, String)> {
    match command {
        ViewportCommand::BeginImportReposition { target } => {
            begin_import_reposition(target, request_id, origin, outbox, state);
            Ok(())
        }
        ViewportCommand::SetImportRepositionTransform {
            delta_project,
            rotation_z_deg,
        } => {
            set_transform(
                delta_project,
                rotation_z_deg,
                request_id,
                origin,
                outbox,
                state,
            );
            Ok(())
        }
        ViewportCommand::SetImportRepositionPivotMode { mode } => {
            set_pivot_mode(mode, request_id, origin, outbox, state);
            Ok(())
        }
        ViewportCommand::SetImportRepositionSubMode { sub_mode } => {
            set_sub_mode(sub_mode, request_id, origin, outbox, state);
            Ok(())
        }
        ViewportCommand::SetImportRepositionSnapIncrements { enabled } => {
            set_snap_increments(enabled, request_id, origin, outbox, state);
            Ok(())
        }
        ViewportCommand::ResetImportReposition => {
            reset_preview(request_id, origin, outbox, state);
            Ok(())
        }
        ViewportCommand::ApplyImportReposition => {
            apply_reposition(request_id, origin, outbox, state);
            Ok(())
        }
        ViewportCommand::CancelImportReposition => {
            cancel_reposition(request_id, origin, outbox, state);
            Ok(())
        }
        other => Err((other, request_id)),
    }
}

fn begin_import_reposition(
    target: viewport_protocol::SceneAnchor,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if let Err(error) = target.validate() {
        reject_for_origin(outbox, origin, request_id, error.to_string());
        return;
    }
    if state.candidate.is_some()
        || !state.spawned.0
        || state.timeline_interaction.locked()
        || state.reload.requested
    {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Imported model repositioning is unavailable during stage activation".to_owned(),
        );
        return;
    }
    let current_source = state
        .current_projection
        .as_deref()
        .map_or(HierarchySource::Prim, |projection| projection.source());
    if current_source != HierarchySource::Prim {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Imported model repositioning is only available in Prim hierarchy mode".to_owned(),
        );
        return;
    }
    let Some(live_stage) = state.stage.as_deref() else {
        reject_for_origin(outbox, origin, request_id, "stage is not loaded".to_owned());
        return;
    };
    if live_stage.is_authoring_frozen() {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "LiveStage authoring is leased by Project publication".to_owned(),
        );
        return;
    }
    if let Err(reason) = validate_import_reposition_target(&live_stage.stage, &target.prim_path) {
        reject_for_origin(outbox, origin, request_id, reason);
        return;
    }
    if !state.scene_index.contains_logical_anchor(&target) {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Reposition target does not exist in the active scene hierarchy".to_owned(),
        );
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Imported model repositioning runtime is unavailable".to_owned(),
        );
        return;
    };
    let Some(interaction) = state.interaction.as_deref_mut() else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Interaction authority unavailable".to_owned(),
        );
        return;
    };

    // Enforce strict tool mutual exclusion: cancel any active reposition,
    // section, crop, or surface alignment lease cleanly before opening Move.
    let view = state.camera_access.p0();
    let input_ref = view.input.as_deref();
    if let Some((_, Some(prev_entity), Some(saved))) = reposition.take_session() {
        restore_preview_entity(&mut state.commands, prev_entity, saved);
    }
    if interaction.active() {
        if let (Some(section), Some(input)) = (state.section_box.as_deref_mut(), input_ref) {
            interaction.end_current_tool(true, section, state.crop.as_deref_mut(), input);
        } else {
            interaction.end_import_reposition(input_ref);
        }
    }

    let stage_generation = state.configuration.p0().activation_generation;
    let stream_generation = input_ref.map_or(0, |input| input.generation);
    let Some(tool_token) =
        interaction.begin_import_reposition(input_ref, origin, stage_generation, stream_generation)
    else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Cannot start imported model repositioning during another gesture".to_owned(),
        );
        return;
    };

    let session =
        match ImportRepositionSession::from_stage(&live_stage.stage, target.clone(), tool_token) {
            Ok(session) => session,
            Err(error) => {
                interaction.end_import_reposition(input_ref);
                reject_for_origin(outbox, origin, request_id, error.to_string());
                return;
            }
        };

    let preview_entity = state.scene_index.resolve(&target);
    let saved_preview = preview_entity.and_then(|entity| {
        state
            .preview_transforms
            .get(entity)
            .ok()
            .map(|(transform, residual, full_local)| SavedPreviewTransform {
                transform: *transform,
                residual_affine: residual.copied(),
                full_local_affine: full_local.copied(),
            })
    });

    reposition.begin(session, preview_entity, saved_preview);

    // Ensure the moving import root is the active selection if not already.
    let already_sole = state.selected_targets.0.targets.len() == 1
        && state.selected_targets.0.targets[0] == target
        && state.selected_targets.0.primary.as_ref() == Some(&target);
    if !already_sole {
        let _ = selection_dispatch::apply_selection_command(
            ViewportCommand::ReplaceSelection {
                targets: vec![target.clone()],
                primary: Some(target),
            },
            request_id,
            origin,
            outbox,
            &mut state.selected_prim,
            &mut state.selected_targets,
            &state.scene_index,
        );
    }
}

fn require_active_reposition<'a>(
    state: &'a mut ApplyViewportCommandState<'_, '_>,
    origin: &CommandOrigin,
    request_id: String,
    outbox: &mut ViewportEventOutbox,
) -> Option<()> {
    let active = state
        .import_reposition
        .as_deref()
        .is_some_and(ImportRepositionState::is_active);
    if !active {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "No active imported model repositioning session".to_owned(),
        );
        return None;
    }
    if let Some(interaction) = state.interaction.as_deref()
        && interaction
            .tool_origin()
            .is_some_and(|owner| owner != origin)
    {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "The active repositioning session belongs to a different controller".to_owned(),
        );
        return None;
    }
    Some(())
}

fn set_transform(
    delta_project: [f64; 3],
    rotation_z_deg: f64,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if !delta_project.iter().all(|value| value.is_finite()) || !rotation_z_deg.is_finite() {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Reposition transform values must be finite".to_owned(),
        );
        return;
    }
    if require_active_reposition(state, origin, request_id.clone(), outbox).is_none() {
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        return;
    };
    let preview_entity = reposition.preview_entity();
    let updated_local = reposition.session_mut().and_then(|session| {
        session
            .set_transform_project(delta_project, rotation_z_deg)
            .then(|| session.current_local())
    });
    if let Some(local) = updated_local {
        if let Some(entity) = preview_entity {
            apply_preview_to_entity(&mut state.commands, entity, local);
        }
        if let Some(interaction) = state.interaction.as_deref_mut() {
            interaction.invalidate();
        }
    } else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Failed to apply reposition transform".to_owned(),
        );
    }
}

fn set_pivot_mode(
    mode: ImportRepositionPivotMode,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if require_active_reposition(state, origin, request_id, outbox).is_none() {
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        return;
    };
    if let Some(session) = reposition.session_mut() {
        match mode {
            ImportRepositionPivotMode::Origin => session.set_pivot_mode_origin(),
            ImportRepositionPivotMode::Custom => {
                session.sub_mode = ImportRepositionSubMode::PickPivot;
                session.hover_snap_world = None;
            }
        }
        if let Some(interaction) = state.interaction.as_deref_mut() {
            interaction.invalidate();
        }
    }
}

fn set_sub_mode(
    sub_mode: ImportRepositionSubMode,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if require_active_reposition(state, origin, request_id, outbox).is_none() {
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        return;
    };
    if let Some(session) = reposition.session_mut() {
        session.sub_mode = sub_mode;
        session.hover_snap_world = None;
        if let Some(interaction) = state.interaction.as_deref_mut() {
            interaction.invalidate();
        }
    }
}

fn set_snap_increments(
    enabled: bool,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if require_active_reposition(state, origin, request_id, outbox).is_none() {
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        return;
    };
    if let Some(session) = reposition.session_mut() {
        session.snap_increments = enabled;
        if let Some(interaction) = state.interaction.as_deref_mut() {
            interaction.invalidate();
        }
    }
}

fn reset_preview(
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if require_active_reposition(state, origin, request_id, outbox).is_none() {
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        return;
    };
    let preview_entity = reposition.preview_entity();
    let local = reposition.session_mut().map(|session| {
        session.reset_preview();
        session.current_local()
    });
    if let (Some(entity), Some(local)) = (preview_entity, local) {
        apply_preview_to_entity(&mut state.commands, entity, local);
    }
    if let Some(interaction) = state.interaction.as_deref_mut() {
        interaction.invalidate();
    }
}

fn apply_reposition(
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if require_active_reposition(state, origin, request_id.clone(), outbox).is_none() {
        return;
    }
    let Some(live_stage) = state.stage.as_deref() else {
        reject_for_origin(outbox, origin, request_id, "stage is not loaded".to_owned());
        return;
    };
    if live_stage.is_authoring_frozen() {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "LiveStage authoring is leased by Project publication".to_owned(),
        );
        return;
    }
    let Some(reposition) = state.import_reposition.as_deref_mut() else {
        return;
    };
    let Some((session, preview_entity, saved_preview)) = reposition.take_session() else {
        return;
    };
    let view = state.camera_access.p0();
    let input_ref = view.input.as_deref();
    if let Some(interaction) = state.interaction.as_deref_mut() {
        interaction.end_import_reposition(input_ref);
    }

    // No-op Apply: close cleanly with zero USD write, zero undo entry, and
    // zero dirty-state change.
    if !session.has_pending_changes() {
        if let (Some(entity), Some(saved)) = (preview_entity, saved_preview) {
            restore_preview_entity(&mut state.commands, entity, saved);
        }
        return;
    }

    if let Err(reason) =
        validate_import_reposition_target(&live_stage.stage, &session.target.prim_path)
    {
        if let (Some(entity), Some(saved)) = (preview_entity, saved_preview) {
            restore_preview_entity(&mut state.commands, entity, saved);
        }
        reject_for_origin(outbox, origin, request_id, reason);
        return;
    }

    // Author exact f64 matrix4d in ONE atomic TransformHistory entry WITHOUT
    // `stage.with_authored(...)` so LiveStage notice reconciliation keeps
    // Transform, GlobalTransform, bounds, BVH, picking, selection outlines,
    // recovery checkpoints, and save state 100% synchronized.
    let target_matrix = session.current_local_mat4d();
    if let Err(error) = state.histories.transforms.author_matrix(
        &live_stage.stage,
        &session.target.prim_path,
        target_matrix,
    ) {
        if let (Some(entity), Some(saved)) = (preview_entity, saved_preview) {
            restore_preview_entity(&mut state.commands, entity, saved);
        }
        reject_for_origin(outbox, origin, request_id, error.to_string());
        return;
    }

    state.histories.record(EditorHistoryDomain::Transform);
    emit_editor_completed(
        outbox,
        request_id,
        EditorOperation::SetTransform,
        vec![session.target.prim_path],
        &state.histories,
    );
}

fn cancel_reposition(
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    if require_active_reposition(state, origin, request_id, outbox).is_none() {
        return;
    }
    let view = state.camera_access.p0();
    let input_ref = view.input.as_deref();
    cancel_active_import_reposition(
        state.import_reposition.as_deref_mut(),
        state.interaction.as_deref_mut(),
        input_ref,
        &mut state.commands,
    );
}
