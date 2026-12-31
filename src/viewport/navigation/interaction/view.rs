//! Observe the authoritative renderer view and publish interaction projections.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use usd_bevy::route::gpu_instancing::GpuPointPicker;
use viewport_protocol::viewport::interaction::InteractionStamp;
use viewport_protocol::{ViewportEvent, ViewportEventEnvelope};

use super::{ActionContext, InteractionState};
use crate::viewport::navigation::camera::CameraMount;
use crate::viewport::navigation::input::{ViewerInteractionGate, ViewportNavigationInput};
use crate::viewport::navigation::section_box::{SectionBoxState, SectionClipProjectionState};
use crate::viewport::navigation::selection::{
    HoveredTarget, SelectedTargets, hover::pick_view_stamp,
};
use crate::viewport::presentation::{ViewerSettingsState, ViewportEventOutbox};
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::stage::{Spawned, StageInfo};

#[derive(SystemParam)]
pub(crate) struct InteractionView<'w, 's> {
    pub(crate) controller: super::ControllerAuthority<'w>,
    pub(crate) input: Option<Res<'w, ViewportNavigationInput>>,
    hovered: Option<Res<'w, HoveredTarget>>,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera,
            &'static GlobalTransform,
            &'static Transform,
            Option<&'static Projection>,
        ),
        With<Camera3d>,
    >,
    gpu_picker: Option<Res<'w, GpuPointPicker>>,
    section_clip: Option<Res<'w, SectionClipProjectionState>>,
    cap_status:
        Option<Res<'w, crate::viewport::navigation::section_box::clipping::caps::CapRuntimeStatus>>,
}

#[derive(SystemParam)]
pub(crate) struct PublishInteractionExtras<'w> {
    settings: Option<Res<'w, ViewerSettingsState>>,
    mount: Option<Res<'w, CameraMount>>,
    import_reposition:
        Option<Res<'w, crate::viewport::navigation::import_reposition::ImportRepositionState>>,
}

impl InteractionView<'_, '_> {
    pub(crate) fn stamp(
        &self,
        stage_generation: u64,
        scene_revision: u64,
        hierarchy_revision: u64,
        selection_revision: u64,
        section: Option<&SectionBoxState>,
    ) -> (InteractionStamp, bool) {
        let current =
            self.cameras
                .single()
                .ok()
                .and_then(|(entity, camera, global, local, projection)| {
                    pick_view_stamp(
                        entity,
                        camera,
                        global,
                        local,
                        projection,
                        self.gpu_picker
                            .as_deref()
                            .map(GpuPointPicker::view_revision),
                        section
                            .filter(|section| section.enabled)
                            .map(|section| section.revision),
                        self.section_clip
                            .as_deref()
                            .map(SectionClipProjectionState::pick_revision),
                    )
                });
        let camera_revision = self
            .hovered
            .as_ref()
            .and_then(|hovered| hovered.current_view_revision(current));
        let stamp = InteractionStamp {
            stage_generation,
            scene_revision,
            hierarchy_revision,
            selection_revision,
            stream_generation: self.input.as_ref().map_or(0, |input| input.generation),
            gesture_revision: self
                .input
                .as_ref()
                .map_or(0, |input| input.gesture_revision()),
            camera_revision: camera_revision.unwrap_or(0),
        };
        let ready = camera_revision.is_some()
            && self
                .input
                .as_ref()
                .is_some_and(|input| input.idle_for_actions());
        (stamp, ready)
    }
}

pub(crate) fn publish_interaction(
    mut state: ResMut<InteractionState>,
    view: InteractionView,
    stage: Option<Res<StageInfo>>,
    spawned: Option<Res<Spawned>>,
    scene: Res<SceneAnchorIndex>,
    projection: Option<Res<CurrentHierarchyProjection>>,
    selection: Res<SelectedTargets>,
    section: Res<SectionBoxState>,
    crop: Option<Res<crate::viewport::navigation::section_box::crop::ViewportCrop>>,
    crop_fit: crate::viewport::navigation::section_box::crop::CropFitSources,
    extras: PublishInteractionExtras,
    gate: ViewerInteractionGate,
    mut group_cache: Local<
        Option<(
            (u64, u64, viewport_protocol::HierarchySource, u64, u64),
            viewport_protocol::HierarchyGroupCoverageSnapshot,
        )>,
    >,
    mut outbox: Option<ResMut<ViewportEventOutbox>>,
    mut inbox: Option<ResMut<crate::viewport::presentation::ViewportCommandInbox>>,
) {
    if !state.has_subscriber() || !view.controller.is_current(state.subscriber_session()) {
        return;
    }
    let (stamp, view_ready) = view.stamp(
        stage
            .as_ref()
            .map_or(0, |stage| stage.activation_generation),
        scene.revision(),
        projection
            .as_ref()
            .map_or(0, |projection| projection.revision()),
        selection.revision(),
        Some(&section),
    );
    let ready = !state.blocked()
        && (view_ready || state.active())
        && !gate.locked()
        && spawned.as_ref().is_some_and(|spawned| spawned.0);
    let raw_hit = if ready
        && view.input.as_ref().is_some_and(|input| input.focused)
        && view
            .input
            .as_ref()
            .is_some_and(|input| input.pick_admitted())
    {
        view.hovered
            .as_ref()
            .and_then(|hovered| hovered.completed_hit())
    } else {
        None
    };
    let mut actions = action_context(
        ready,
        state.has_subscriber(),
        extras.mount.as_deref(),
        &selection.0,
        extras.settings.as_deref(),
        Some(&section),
        state.active(),
        state.dragging(),
    );
    actions.alignment_active = state.alignment_active();
    actions.reposition_active = state.import_reposition_active();
    actions.crop = crop
        .as_ref()
        .map_or_else(Default::default, |crop| crop.read_model());
    actions.crop_selection_ready =
        crop_fit.selection_ready(&selection.0.targets, &scene, selection.revision());
    state.qualify_actions(stamp, &mut actions, &scene, &crop_fit, false);
    if let Some(clip) = view.section_clip.as_ref() {
        actions.crop.surface_clipping_active = clip.active_volumes();
        actions.crop.unsupported_surface_count = clip.crop_unsupported_count;
    }
    if let Some(cap_status) = view.cap_status.as_ref() {
        actions.crop.section_caps_supported = cap_status.supported;
        actions.crop.uncapped_surface_count = cap_status.uncapped_surface_count;
    }
    let resolved = raw_hit.and_then(|_| {
        view.hovered
            .as_ref()
            .and_then(|hovered| hovered.anchor.as_ref())
    });
    let logical_hover = raw_hit.and_then(|_| {
        let provider = projection.as_deref()?;
        view.hovered
            .as_ref()?
            .logical_hover_group(scene.revision(), provider)
    });
    if let Some(provider) = projection
        .as_deref()
        .filter(|_| !gate.locked() && spawned.as_ref().is_some_and(|spawned| spawned.0))
    {
        let key = (
            stamp.stage_generation,
            stamp.scene_revision,
            provider.source(),
            provider.revision(),
            selection.revision(),
        );
        if group_cache
            .as_ref()
            .is_none_or(|(previous, _)| *previous != key)
        {
            *group_cache = Some((
                key,
                provider.group_coverage_snapshot(&scene, &selection.0, selection.revision()),
            ));
        }
    } else {
        *group_cache = None;
    }
    let group_coverage = group_cache.as_ref().map(|(_, coverage)| coverage);
    let import_reposition_model = extras.import_reposition.as_deref().and_then(
        crate::viewport::navigation::import_reposition::ImportRepositionState::read_model,
    );
    if let Some(mut model) = state.refresh_with_reposition(
        stamp,
        raw_hit,
        resolved,
        logical_hover.as_ref(),
        group_coverage,
        import_reposition_model,
        actions,
    ) {
        let automatic = state.automatic_context_pending(&model);
        if let Some(request) = state.take_automatic_invocation(&model) {
            if let Some(inbox) = inbox.as_deref_mut() {
                let mut envelope = viewport_protocol::ViewportCommandEnvelope::new(
                    format!("surface-align-{}", model.token),
                    viewport_protocol::ViewportCommand::Interaction { request },
                );
                envelope.source_session = model.session.clone();
                envelope.stage_generation = Some(stamp.stage_generation);
                let pushed = if envelope.source_session.is_some() {
                    inbox.push_authenticated(envelope).is_ok()
                } else {
                    inbox.push_trusted_local(envelope).is_ok()
                };
                if !pushed {
                    state.report_alignment_failure(
                        model.token,
                        "Surface alignment command route unavailable",
                        outbox.as_deref_mut(),
                    );
                }
            } else {
                state.report_alignment_failure(
                    model.token,
                    "Surface alignment command route unavailable",
                    outbox.as_deref_mut(),
                );
            }
        } else if automatic {
            state.report_alignment_failure(
                model.token,
                "Surface alignment is no longer available",
                outbox.as_deref_mut(),
            );
        }
        if automatic {
            model.context = None;
        }
        if let Some(outbox) = outbox.as_deref_mut() {
            outbox.push(ViewportEventEnvelope::new(
                None,
                ViewportEvent::InteractionChanged { state: model },
            ));
        }
    }
}

/// Both publication and admission use the same context construction. Only
/// authenticated controller subscriptions reach this evaluator.
pub(crate) fn action_context<'a>(
    ready: bool,
    controller: bool,
    mount: Option<&CameraMount>,
    selection: &'a viewport_protocol::SelectionReadModel,
    settings: Option<&ViewerSettingsState>,
    section: Option<&SectionBoxState>,
    tool_active: bool,
    tool_dragging: bool,
) -> ActionContext<'a> {
    ActionContext {
        ready,
        controller,
        camera_free: mount.is_some_and(|mount| matches!(mount, CameraMount::Arcball)),
        selection,
        section_enabled: settings.is_some_and(|settings| settings.section_box_enabled()),
        section_visible: section.is_some_and(|section| section.visible),
        crop: Default::default(),
        crop_selection_ready: false,
        tool_active,
        tool_dragging,
        target: None,
        contextual: false,
        surface_ready: false,
        alignment_active: false,
        reposition_active: false,
        eligibility: Default::default(),
    }
}
