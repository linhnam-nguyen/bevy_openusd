//! Authenticated interaction request adaptation. Domain availability and
//! tokens are validated by the renderer's interaction authority.

use viewport_protocol::ViewportCommand;
use viewport_protocol::viewport::interaction::InteractionRequest;

use super::state::ApplyViewportCommandState;
use crate::viewport::navigation::interaction::{
    ActionResolution, CommandAdmission, ControllerEffectPermit, ToolScope, action_context,
    command_admission,
};

pub(super) fn resolve_request(
    request: &InteractionRequest,
    origin: &crate::api::CommandOrigin,
    state: &mut ApplyViewportCommandState<'_, '_>,
    _permit: &ControllerEffectPermit<'_>,
) -> Result<Option<ViewportCommand>, &'static str> {
    // The caller already qualified this origin under the execution fence.
    // Do not reacquire a non-reentrant read permit here (a writer may wait).
    let Some(interaction) = state.interaction.as_deref_mut() else {
        return Err("Interaction authority unavailable");
    };
    if matches!(request, InteractionRequest::Subscribe) {
        // WebRTC admission already rejects observers; native admission verifies
        // the attachment's session. In-process callers have no wire identity.
        interaction.subscribe(origin.session().cloned());
        return Ok(None);
    }
    if state.candidate.is_some() || state.timeline_interaction.locked() || !state.spawned.0 {
        return Err("Interaction is unavailable during stage activation");
    }
    let view = state.camera_access.p0();
    let Some(input) = view.input.as_deref() else {
        return Err("Viewport input unavailable");
    };
    let (stamp, ready) = view.stamp(
        state.configuration.p0().activation_generation,
        state.scene_index.revision(),
        state
            .current_projection
            .as_ref()
            .map_or(0, |projection| projection.revision()),
        state.selected_targets.revision(),
        state.section_box.as_deref(),
    );
    let mut actions = action_context(
        !interaction.blocked() && (ready || interaction.active()),
        interaction.has_subscriber(),
        Some(&state.camera_mount),
        &state.selected_targets.0,
        Some(&state.viewer_settings),
        state.section_box.as_deref(),
        interaction.active(),
        interaction.dragging(),
    );
    actions.crop = state
        .crop
        .as_ref()
        .map_or_else(Default::default, |crop| crop.read_model());
    actions.crop_selection_ready = state.crop_fit.selection_ready(
        &state.selected_targets.0.targets,
        &state.scene_index,
        stamp.selection_revision,
    );
    let resolution = interaction.invoke(origin.session(), request, stamp, actions)?;
    match resolution {
        ActionResolution::Command(command) => Ok(Some(command)),
        ActionResolution::FitCrop { selection } => {
            let targets = selection.then_some(state.selected_targets.0.targets.as_slice());
            let (min, max) = state
                .crop_fit
                .bounds(targets, &state.scene_index, stamp.selection_revision)
                .ok_or("Crop fit bounds are unavailable or still being resolved")?;
            let crop = state.crop.as_deref_mut().ok_or("Crop unavailable")?;
            crop.fit(stamp.stage_generation, min, max)?;
            Ok(None)
        }
        ActionResolution::BeginCrop => {
            let crop = state.crop.as_deref().ok_or("Crop unavailable")?;
            if input.buttons != viewport_protocol::PointerButtons::default()
                || !interaction.begin_crop(
                    input,
                    origin,
                    ToolScope {
                        stage: stamp.stage_generation,
                        scene: stamp.scene_revision,
                        selection: stamp.selection_revision,
                        stream: stamp.stream_generation,
                    },
                    crop,
                )
            {
                return Err("Cannot start crop manipulation during another gesture");
            }
            Ok(None)
        }
        ActionResolution::Uncrop => {
            if interaction.crop_tool_active() {
                let crop = state.crop.as_deref_mut().ok_or("Crop unavailable")?;
                interaction.end_tool(true, &mut crop.box_pose, input);
            }
            state.crop.as_deref_mut().ok_or("Crop unavailable")?.clear();
            Ok(None)
        }
        ActionResolution::BeginSection => {
            let Some(section) = state.section_box.as_deref() else {
                return Err("Section Box is unavailable");
            };
            if input.buttons != viewport_protocol::PointerButtons::default()
                || !interaction.begin_section(
                    true,
                    input,
                    origin,
                    ToolScope {
                        stage: stamp.stage_generation,
                        scene: stamp.scene_revision,
                        selection: stamp.selection_revision,
                        stream: stamp.stream_generation,
                    },
                    section,
                )
            {
                return Err("Cannot start section manipulation during another gesture");
            }
            Ok(None)
        }
        ActionResolution::FinishTool | ActionResolution::CancelTool => {
            if interaction.tool_origin() != Some(origin) {
                return Err("The active tool belongs to a different controller");
            }
            if matches!(resolution, ActionResolution::FinishTool)
                && (interaction.dragging() || input.buttons.primary)
            {
                return Err("Finish requires the final drag pose to be captured");
            }
            let Some(section) = state.section_box.as_deref_mut() else {
                return Err("Section Box is unavailable");
            };
            interaction.end_current_tool(
                matches!(resolution, ActionResolution::CancelTool),
                section,
                state.crop.as_deref_mut(),
                input,
            );
            Ok(None)
        }
        ActionResolution::DismissContext => Ok(None),
    }
}

/// Apply the same lease policy to legacy presenters and internal commands.
pub(super) fn admit_direct(
    command: &ViewportCommand,
    state: &mut ApplyViewportCommandState<'_, '_>,
) -> Result<(), &'static str> {
    let Some(interaction) = state.interaction.as_deref_mut() else {
        return Ok(());
    };
    match command_admission(command, interaction.owns_pointer()) {
        CommandAdmission::Allow => {
            if matches!(command, ViewportCommand::ReloadSession) {
                if let Some(crop) = state.crop.as_deref_mut() {
                    crop.clear();
                }
            }
            Ok(())
        }
        CommandAdmission::Reject => Err("Command conflicts with exclusive viewport tool"),
        CommandAdmission::CancelTool => {
            let view = state.camera_access.p0();
            if let (Some(section), Some(input)) =
                (state.section_box.as_deref_mut(), view.input.as_deref())
            {
                interaction.end_current_tool(true, section, state.crop.as_deref_mut(), input);
            }
            if matches!(command, ViewportCommand::ReloadSession) {
                if let Some(crop) = state.crop.as_deref_mut() {
                    crop.clear();
                }
            }
            Ok(())
        }
    }
}
