use super::super::helpers::{emit_editor_completed, emit_snapshot, reject_for_origin};
use super::state::ApplyViewportCommandState;
use crate::api::ViewportEventOutbox;
use crate::viewport::presentation::queues::CommandOrigin;
use viewport_protocol::EditorOperation;

pub(super) fn set_variant_selection(
    request_id: String,
    origin: &CommandOrigin,
    prim_path: String,
    set_name: String,
    option: String,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    state
        .tuning
        .variants
        .insert((prim_path.clone(), set_name.clone()), option.clone());
    if let Some(stage) = state.stage.as_deref() {
        if stage.is_authoring_frozen() {
            reject_for_origin(
                outbox,
                origin,
                request_id,
                "LiveStage authoring is leased by Project publication".to_owned(),
            );
            return;
        }
        let suppression = stage.mark_authored_guard(prim_path.clone());
        if let Err(error) =
            state
                .histories
                .authoring
                .set_variant(&stage.stage, &prim_path, &set_name, &option)
        {
            reject_for_origin(outbox, origin, request_id, error.to_string());
            return;
        }
        suppression.commit();
        if let Some(pins) = state.edit_pins.as_deref_mut() {
            pins.record_path(stage.stage_identity(), prim_path.clone());
        }
        state
            .histories
            .record(super::super::state::EditorHistoryDomain::Authoring);
    }
    emit_snapshot(
        outbox,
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
            .map(crate::comparison::presentation::ComparisonPresentationState::read_model),
    );
    emit_editor_completed(
        outbox,
        request_id,
        EditorOperation::SetVariantSelection,
        vec![format!("{prim_path}.{set_name}")],
        &state.histories,
    );
}
