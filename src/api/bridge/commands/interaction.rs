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
    request_id: &str,
    source_frame: Option<&crate::viewport::navigation::selection::rectangle_frame::FrameStamp>,
    state: &mut ApplyViewportCommandState<'_, '_>,
    outbox: &mut crate::api::ViewportEventOutbox,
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
    let (stamp, ready) = {
        let view = state.camera_access.p0();
        if view.input.is_none() {
            return Err("Viewport input unavailable");
        }
        view.stamp(
            state.configuration.p0().activation_generation,
            state.scene_index.revision(),
            state
                .current_projection
                .as_ref()
                .map_or(0, |projection| projection.revision()),
            state.selected_targets.revision(),
            state.section_box.as_deref(),
        )
    };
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
    actions.alignment_active = interaction.alignment_active();
    actions.reposition_active = interaction.import_reposition_active();
    actions.crop = state
        .crop
        .as_ref()
        .map_or_else(Default::default, |crop| crop.read_model());
    actions.crop_selection_ready = state.crop_fit.selection_ready(
        &state.selected_targets.0.targets,
        &state.scene_index,
        stamp.selection_revision,
    );
    let scope = ToolScope {
        stage: stamp.stage_generation,
        scene: stamp.scene_revision,
        selection: stamp.selection_revision,
        stream: stamp.stream_generation,
    };
    if matches!(
        request,
        InteractionRequest::Invoke {
            action_id,
            context_id: Some(_),
            ..
        } if matches!(action_id.as_str(), "context.frame" | "section.enable" | "surface.align")
    ) && !interaction.context_frame_matches(stamp, source_frame)
    {
        return Err("Context geometry changed or is not qualified");
    }
    // Full contextual geometry is rechecked above; repeat scoped bounds only
    // for the action that needs them, not Hide/Select or toolbar hover.
    let revalidate_bounds = matches!(
        request,
        InteractionRequest::Invoke {
            action_id,
            context_id: Some(_),
            ..
        } if matches!(action_id.as_str(), "context.frame" | "section.enable")
    );
    interaction.qualify_actions(
        stamp,
        &mut actions,
        &state.scene_index,
        &state.crop_fit,
        revalidate_bounds,
    );
    let resolution = interaction.invoke(origin.session(), request, stamp, actions)?;
    match resolution {
        ActionResolution::Command(command) => Ok(Some(command)),
        ActionResolution::Visibility { mode, targets } => {
            state.queue_tree_command(
                crate::api::ViewportTreeCommand::ScopedVisibility {
                    request_id: request_id.to_owned(),
                    mode,
                    targets,
                    selection_revision: stamp.selection_revision,
                    scene_revision: stamp.scene_revision,
                    stage_generation: stamp.stage_generation,
                    source_session: origin.session().cloned(),
                    stream_generation: stamp.stream_generation,
                    gesture_revision: stamp.gesture_revision,
                },
                origin.clone(),
                stamp.stage_generation,
                outbox,
            );
            Ok(None)
        }
        ActionResolution::Frame { targets } => {
            let scene_sources = match targets.as_deref() {
                None => Some(
                    state
                        .crop_fit
                        .scene_framing_sources()
                        .ok_or("Complete framing bounds unavailable")?,
                ),
                Some(_) => None,
            };
            let selection_bounds = match targets.as_deref() {
                None => None,
                Some(targets) if targets == state.selected_targets.0.targets.as_slice() => state
                    .crop_fit
                    .bounds(Some(targets), &state.scene_index, stamp.selection_revision),
                Some(targets) if source_frame.is_some() => state
                    .crop_fit
                    .contextual_bounds(targets, &state.scene_index),
                _ => None,
            };
            if targets.is_some() && selection_bounds.is_none() {
                return Err("Complete framing bounds unavailable");
            }
            if !matches!(
                *state.camera_mount,
                crate::viewport::navigation::camera::CameraMount::Arcball
            ) {
                return Err("Authored camera is mounted");
            }
            let config = state
                .camera_navigation
                .as_deref()
                .copied()
                .unwrap_or_default();
            let mut cameras = state.camera_access.p1();
            let (_, camera, mut transform, mut rig, mut projection, mut orbit) = cameras
                .single_mut()
                .map_err(|_| "Free camera unavailable")?;
            if !camera.is_active {
                return Err("Free camera unavailable");
            }
            use crate::viewport::navigation::camera::{
                FramingOutcome, apply_framing_fit, effective_viewport_size,
                frame_bounds_for_camera, framing_for_scene_extent,
            };
            let size = effective_viewport_size(Some(camera));
            let outcome = match (scene_sources, selection_bounds) {
                (Some((extent, framing_geometry)), _) => framing_for_scene_extent(
                    extent,
                    framing_geometry,
                    &rig,
                    &projection,
                    size,
                    &config,
                ),
                (None, Some(bounds)) => {
                    frame_bounds_for_camera(Some(bounds), &rig, &projection, size, &config)
                }
                (None, None) => return Err("Complete framing bounds unavailable"),
            };
            let FramingOutcome::Fit(fit) = outcome else {
                return Err("Cannot frame scope in the current camera");
            };
            apply_framing_fit(
                fit,
                &mut rig,
                &mut transform,
                Some(&mut orbit),
                Some(&mut projection),
                size,
            );
            state.fly_to.cancel();
            Ok(None)
        }
        ActionResolution::SectionScope(targets) => {
            if targets == state.selected_targets.0.targets {
                return Ok(Some(ViewportCommand::SetSectionBox { enabled: true }));
            }
            if source_frame.is_none()
                || state
                    .crop_fit
                    .contextual_bounds(&targets, &state.scene_index)
                    .is_none()
            {
                return Err("Complete contextual Section Box bounds unavailable");
            }
            let section = state
                .section_box
                .as_deref_mut()
                .ok_or("Section Box unavailable")?;
            section.set_context_targets(targets, stamp.stage_generation);
            Ok(Some(ViewportCommand::SetSectionBox { enabled: true }))
        }
        ActionResolution::BeginAlignment => {
            let view = state.camera_access.p0();
            let Some(input) = view.input.as_deref() else {
                return Err("Viewport input unavailable");
            };
            if input.buttons != viewport_protocol::PointerButtons::default()
                || !interaction.begin_alignment(input, origin, scope)
            {
                return Err("Cannot start surface alignment during another gesture");
            }
            state.fly_to.cancel();
            Ok(None)
        }
        ActionResolution::AlignSurface(surface) => {
            if source_frame != Some(surface.frame.as_ref()) {
                return Err("Surface geometry changed after the pick");
            }
            if !matches!(
                *state.camera_mount,
                crate::viewport::navigation::camera::CameraMount::Arcball
            ) {
                return Err("Authored camera is mounted");
            }
            {
                let mut cameras = state.camera_access.p1();
                let (_, camera, mut transform, mut rig, projection, mut orbit) = cameras
                    .single_mut()
                    .map_err(|_| "Free camera unavailable")?;
                if !camera.is_active {
                    return Err("Free camera unavailable");
                }
                let candidate = crate::viewport::navigation::interaction::aligned_rig(
                    &rig,
                    &transform,
                    &projection,
                    surface.point,
                    surface.normal,
                )
                .ok_or("Surface cannot be aligned in the current camera")?;
                crate::viewport::navigation::camera::apply_rig(&candidate, &mut transform);
                *rig = candidate;
                crate::viewport::navigation::camera::sync_pan_orbit_from_arcball(&rig, &mut orbit);
            }
            state.fly_to.cancel();
            if let Some(input) = state.camera_access.p0().input.as_deref() {
                interaction.end_alignment(input);
            }
            Ok(None)
        }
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
            let view = state.camera_access.p0();
            let Some(input) = view.input.as_deref() else {
                return Err("Viewport input unavailable");
            };
            if input.buttons != viewport_protocol::PointerButtons::default()
                || !interaction.begin_crop(input, origin, scope, crop)
            {
                return Err("Cannot start crop manipulation during another gesture");
            }
            Ok(None)
        }
        ActionResolution::Uncrop => {
            if interaction.crop_tool_active() {
                let crop = state.crop.as_deref_mut().ok_or("Crop unavailable")?;
                let view = state.camera_access.p0();
                let Some(input) = view.input.as_deref() else {
                    return Err("Viewport input unavailable");
                };
                interaction.end_tool(true, &mut crop.box_pose, input);
            }
            state.crop.as_deref_mut().ok_or("Crop unavailable")?.clear();
            Ok(None)
        }
        ActionResolution::BeginSection => {
            let Some(section) = state.section_box.as_deref() else {
                return Err("Section Box is unavailable");
            };
            let view = state.camera_access.p0();
            let Some(input) = view.input.as_deref() else {
                return Err("Viewport input unavailable");
            };
            if input.buttons != viewport_protocol::PointerButtons::default()
                || !interaction.begin_section(true, input, origin, scope, section)
            {
                return Err("Cannot start section manipulation during another gesture");
            }
            Ok(None)
        }
        ActionResolution::FinishTool | ActionResolution::CancelTool => {
            if interaction.tool_origin() != Some(origin) {
                return Err("The active tool belongs to a different controller");
            }
            let view = state.camera_access.p0();
            let Some(input) = view.input.as_deref() else {
                return Err("Viewport input unavailable");
            };
            if interaction.import_reposition_active() {
                if matches!(resolution, ActionResolution::FinishTool) {
                    return Err("Use ApplyImportReposition to commit imported model repositioning");
                }
                super::import_reposition::cancel_active_import_reposition(
                    state.import_reposition.as_deref_mut(),
                    Some(interaction),
                    Some(input),
                    &mut state.commands,
                );
                return Ok(None);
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
            super::import_reposition::cancel_active_import_reposition(
                state.import_reposition.as_deref_mut(),
                Some(interaction),
                view.input.as_deref(),
                &mut state.commands,
            );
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
