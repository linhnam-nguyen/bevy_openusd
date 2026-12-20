//! Prepared rectangle execution at the existing PointClick FIFO head.
use bevy::ecs::change_detection::Tick;
use std::sync::Arc;

use bevy::ecs::system::{SystemChangeTick, SystemParam};
use bevy::prelude::*;
use viewport_protocol::viewport::interaction::{InteractionStamp, RectangleSelectionIntent};
use viewport_protocol::{
    HierarchyNodeId, HierarchySource, SceneAnchor, ViewportEvent, ViewportEventEnvelope,
};

use super::SelectedTargets;
use super::hover::PointClick;
use super::rectangle_frame::{FrameFence, FrameRevision, FrameRoute, FrameSources, FrameStamp};
use super::rectangle_selection::{RectangleSources, checked_targets};
use super::rectangle_visibility::{Poll, Request, UNAVAILABLE_REASON, VisibilitySources};
use crate::viewport::navigation::input::{HostUiInputCapture, ViewerInteractionGate};
use crate::viewport::navigation::interaction::{InteractionState, InteractionView};
use crate::viewport::navigation::section_box::clipping::caps::SectionCapQualification;
use crate::viewport::navigation::section_box::{SectionBoxState, SectionClipProjectionState};
use crate::viewport::presentation::queues::CommandOrigin;
use crate::viewport::presentation::{ViewportCommandInbox, ViewportEventOutbox};
use crate::viewport::rendering::scene::SceneAnchorIndex;

pub(super) enum Execution {
    Pending,
    Complete(Result<QualifiedRectangle, String>),
}

pub(super) struct QualifiedRectangle {
    source_revision: FrameRevision,
    targets: Vec<SceneAnchor>,
    frame: Arc<FrameStamp>,
    visibility: Option<Arc<Request>>,
}

/// Renderer-local proof carried by the actual command inbox entry. It cannot
/// be created by an external command envelope or recovered from a request ID.
pub(crate) struct RectangleCommandProof {
    source_revision: FrameRevision,
    frame: Arc<FrameStamp>,
    stamp: InteractionStamp,
    input_epoch: u64,
    viewport_size: Vec2,
    visibility: Option<Arc<Request>>,
}

/// Logical group clicks use the same guarded command queue, but their proof
/// depends on logical membership rather than complete rectangle geometry.
pub(crate) struct GroupCommandProof {
    pub(super) source: HierarchySource,
    pub(super) group: HierarchyNodeId,
    pub(super) members: Vec<SceneAnchor>,
    pub(super) stamp: InteractionStamp,
    pub(super) input_epoch: u64,
    pub(super) viewport_size: Vec2,
}

/// Read the live authority at execution, not a cached PostUpdate stamp. The
/// command system uses a ParamSet so this read cannot alias its mutable owner.
#[derive(SystemParam)]
pub(crate) struct RectangleCommandValidation<'w, 's> {
    frame: FrameSources<'w, 's>,
    click: Option<Res<'w, PointClick>>,
    visibility: VisibilitySources<'w, 's>,
    view: InteractionView<'w, 's>,
    gate: ViewerInteractionGate<'w>,
    capture: Option<Res<'w, HostUiInputCapture>>,
    interaction: Option<Res<'w, InteractionState>>,
    clip: Option<Res<'w, SectionClipProjectionState>>,
    caps: Option<Res<'w, SectionCapQualification>>,
}

impl RectangleCommandValidation<'_, '_> {
    pub(crate) fn current_surface_frame(&self) -> Option<FrameStamp> {
        self.frame.snapshot(FrameRoute::Resident)
    }

    pub(crate) fn validate_group(&self, proof: &GroupCommandProof) -> Result<(), &'static str> {
        if self.gate.locked()
            || self
                .capture
                .as_ref()
                .is_some_and(|capture| capture.wants_pointer)
            || self
                .interaction
                .as_ref()
                .is_some_and(|state| state.owns_pointer())
            || (self.caps.as_ref().is_some_and(|caps| caps.0)
                && self.clip.as_ref().is_some_and(|clip| clip.active_volumes()))
        {
            return Err("Hierarchy group interaction is no longer admitted");
        }
        let input = self
            .view
            .input
            .as_ref()
            .ok_or("Hierarchy group input unavailable at execution")?;
        if !input.focused
            || !input.pick_admitted()
            || input.primary_epoch() != proof.input_epoch
            || input.viewport_size != proof.viewport_size
        {
            return Err("Hierarchy group input scope changed before execution");
        }
        let (mut current, ready) = self
            .frame
            .execution_view(&self.view)
            .ok_or("Hierarchy group view unavailable at execution")?;
        current.gesture_revision = proof.stamp.gesture_revision;
        if !ready || current != proof.stamp {
            return Err("Hierarchy group scope changed before execution");
        }
        let provider = self
            .frame
            .hierarchy_projection()
            .ok_or("Hierarchy provider unavailable at execution")?;
        let scene = self
            .frame
            .scene_index()
            .ok_or("Hierarchy scene unavailable at execution")?;
        if provider.source() != proof.source
            || provider
                .aggregate_members(&proof.group, scene)
                .ok()
                .as_ref()
                != Some(&proof.members)
        {
            return Err("Hierarchy group membership changed before execution");
        }
        Ok(())
    }

    pub(crate) fn validate(&self, proof: &RectangleCommandProof) -> Result<(), &'static str> {
        if self.frame.selection_revision() != Some(proof.stamp.selection_revision) {
            return Err("Rectangle selection revision changed before execution");
        }
        if !self
            .click
            .as_ref()
            .is_some_and(|click| click.rectangle_work.matches(proof.source_revision))
        {
            return Err("Rectangle presentation generation changed before execution");
        }
        if self.gate.locked()
            || self
                .capture
                .as_ref()
                .is_some_and(|capture| capture.wants_pointer)
            || self
                .interaction
                .as_ref()
                .is_some_and(|state| state.owns_pointer())
            || (self.caps.as_ref().is_some_and(|caps| caps.0)
                && self.clip.as_ref().is_some_and(|clip| clip.active_volumes()))
        {
            return Err("Rectangle interaction is no longer admitted");
        }
        let input = self
            .view
            .input
            .as_ref()
            .ok_or("Rectangle input unavailable at execution")?;
        if !input.focused
            || !input.pick_admitted()
            || input.primary_epoch() != proof.input_epoch
            || input.viewport_size != proof.viewport_size
        {
            return Err("Rectangle input scope changed before execution");
        }
        let (mut current, ready) = self
            .frame
            .execution_view(&self.view)
            .ok_or("Rectangle view unavailable at execution")?;
        // A later normal gesture is not itself a cancellation of an earlier
        // FIFO intent. Destructive input/ownership changes advance the epoch.
        current.gesture_revision = proof.stamp.gesture_revision;
        if !ready
            || current != proof.stamp
            || proof.frame.route() != proof.source_revision.route
            || self.frame.snapshot(proof.source_revision.route).as_ref()
                != Some(proof.frame.as_ref())
        {
            return Err("Rectangle presentation changed before execution");
        }
        if let Some(request) = proof.visibility.as_ref() {
            let index = self
                .frame
                .scene_index()
                .ok_or("Rectangle scene unavailable at execution")?;
            if !self.visibility.matches_request(request, index) {
                return Err("Rectangle depth source changed before execution");
            }
        }
        Ok(())
    }
}

struct PreparedRectangle {
    sequence: u64,
    revision: FrameRevision,
    frame_qualified: bool,
    // None means one immutable GPU request is owned by the trial mailbox.
    through: Option<Vec<SceneAnchor>>,
}

#[derive(Default)]
pub(super) struct RectangleWork {
    canonical: FrameFence,
    resident: FrameFence,
    prepared: Option<PreparedRectangle>,
}

impl RectangleWork {
    fn fence(&self, route: FrameRoute) -> &FrameFence {
        match route {
            FrameRoute::Canonical => &self.canonical,
            FrameRoute::Resident => &self.resident,
        }
    }

    fn snapshot(&self, revision: FrameRevision) -> Option<Arc<FrameStamp>> {
        let fence = self.fence(revision.route);
        if !fence.matches(Some(revision.revision)) {
            return None;
        }
        fence.snapshot()
    }

    pub(super) fn qualified_frame(
        &self,
        revision: Option<FrameRevision>,
    ) -> Option<Arc<FrameStamp>> {
        self.snapshot(revision?)
    }

    pub(super) fn matches(&self, revision: FrameRevision) -> bool {
        self.fence(revision.route).matches(Some(revision.revision))
    }

    pub(super) fn observe(
        &mut self,
        frame: &FrameSources<'_, '_>,
        canonical_active: bool,
        resident_active: bool,
        new_through: bool,
        new_visible: bool,
    ) {
        if canonical_active || new_through {
            self.canonical
                .observe(frame.snapshot(FrameRoute::Canonical));
        } else {
            self.canonical.retire();
        }
        if resident_active || new_visible || (new_through && !self.canonical.active()) {
            self.resident.observe(frame.snapshot(FrameRoute::Resident));
        } else {
            self.resident.retire();
        }
    }

    pub(super) fn press_revision(&self, now: Tick, visible_only: bool) -> Option<FrameRevision> {
        let route = if !visible_only && self.canonical.active() {
            FrameRoute::Canonical
        } else {
            FrameRoute::Resident
        };
        let revision = self.fence(route).press_revision(now)?;
        Some(FrameRevision { route, revision })
    }

    pub(super) fn retain(&mut self, sequence: Option<u64>) {
        if self
            .prepared
            .as_ref()
            .is_some_and(|prepared| Some(prepared.sequence) != sequence)
        {
            self.prepared = None;
        }
    }

    pub(super) fn retire(&mut self) {
        self.prepared = None;
        self.canonical.retire();
        self.resident.retire();
    }

    fn finish_frame(&mut self, frame: &FrameSources<'_, '_>, tick: Tick) {
        let canonical = self
            .canonical
            .active()
            .then(|| frame.snapshot(FrameRoute::Canonical))
            .flatten();
        let resident = self
            .resident
            .active()
            .then(|| frame.snapshot(FrameRoute::Resident))
            .flatten();
        let canonical_matched = self.canonical.finish_frame(tick, canonical);
        let resident_matched = self.resident.finish_frame(tick, resident);
        if let Some(prepared) = self.prepared.as_mut() {
            let fence = match prepared.revision.route {
                FrameRoute::Canonical => (&self.canonical, canonical_matched),
                FrameRoute::Resident => (&self.resident, resident_matched),
            };
            prepared.frame_qualified = fence.1 && fence.0.matches(Some(prepared.revision.revision));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute(
        &mut self,
        sequence: u64,
        revision: Option<FrameRevision>,
        intent: RectangleSelectionIntent,
        view: (Entity, &Camera, &GlobalTransform),
        sources: &RectangleSources<'_, '_>,
        visibility: &VisibilitySources<'_, '_>,
        index: &SceneAnchorIndex,
        selection: &SelectedTargets,
        clip: Option<&SectionClipProjectionState>,
        section: Option<&SectionBoxState>,
    ) -> Execution {
        let fail = |reason: &str| Execution::Complete(Err(reason.to_owned()));
        let Some(revision) = revision.filter(|revision| self.matches(*revision)) else {
            return fail("Presentation geometry changed during rectangle gesture");
        };
        if intent.visible_only && revision.route != FrameRoute::Resident {
            return fail("Visible-only rectangle requires a resident presentation proof");
        }
        if intent.visible_only
            && !visibility
                .trial
                .as_ref()
                .is_some_and(|trial| trial.enabled())
        {
            return fail(UNAVAILABLE_REASON);
        }
        if intent.visible_only && clip.is_some_and(SectionClipProjectionState::active_volumes) {
            return fail("Visible-only rectangle selection does not qualify clipping or caps");
        }
        let frame = self.snapshot(revision);
        if let Some(prepared) = self
            .prepared
            .as_mut()
            .filter(|prepared| prepared.sequence == sequence)
        {
            if prepared.revision != revision {
                return fail("Prepared rectangle source changed");
            }
            if !prepared.frame_qualified {
                return Execution::Pending;
            }
            let Some(frame) = frame else {
                return fail("Presentation proof unavailable");
            };
            if let Some(targets) = prepared.through.take() {
                return Execution::Complete(Ok(QualifiedRectangle {
                    source_revision: revision,
                    targets,
                    frame,
                    visibility: None,
                }));
            }
            let Some(trial) = visibility.trial.as_ref() else {
                return fail("GPU visibility service unavailable");
            };
            let Some(request) = trial.pending_request(sequence) else {
                return fail("GPU visibility request retired");
            };
            // Same complete source qualification as submission/extraction; no
            // CPU triangle expansion or rectangle evaluation while waiting.
            if !visibility.matches_request(&request, index) {
                return fail("Visible-only depth source changed while awaiting receipt");
            }
            return match trial.poll(sequence) {
                Poll::Pending => Execution::Pending,
                Poll::Complete(result) => Execution::Complete(result.and_then(|targets| {
                    checked_targets(targets, intent.operation, &selection.0.targets)
                        .map(|targets| QualifiedRectangle {
                            source_revision: revision,
                            targets,
                            frame,
                            visibility: Some(request),
                        })
                        .map_err(|error| error.to_string())
                })),
            };
        }
        let (entity, camera, transform) = view;
        let targets = match sources.select(
            revision.route,
            entity,
            camera,
            transform,
            intent,
            index,
            selection,
            clip,
            section,
        ) {
            Ok(targets) => targets,
            Err(error) => return Execution::Complete(Err(error.to_string())),
        };
        let through = if intent.visible_only {
            let Some(frame) = self.snapshot(revision) else {
                return fail("Presentation proof unavailable");
            };
            let request = match visibility.request(
                sequence, entity, camera, transform, intent, &targets, index, frame,
            ) {
                Ok(request) => request,
                Err(error) => return Execution::Complete(Err(error)),
            };
            let Some(trial) = visibility.trial.as_ref() else {
                return fail("GPU visibility service unavailable");
            };
            if let Err(error) = trial.begin(request) {
                return Execution::Complete(Err(error));
            }
            None
        } else {
            Some(targets)
        };
        self.prepared = Some(PreparedRectangle {
            sequence,
            revision,
            frame_qualified: false,
            through,
        });
        Execution::Pending
    }
}

/// Recheck after Bevy propagates object/parent transforms and visibility.
/// Even a same-Update press/release cannot publish before this proof. A later
/// change is checked again by the FIFO consumer before command publication.
pub(super) fn qualify_rectangle_frame(
    click: Option<ResMut<PointClick>>,
    frame: FrameSources,
    tick: SystemChangeTick,
) {
    if let Some(mut click) = click {
        click.rectangle_work.finish_frame(&frame, tick.this_run());
    }
}

pub(super) fn publish_rectangle(
    sequence: u64,
    intent: RectangleSelectionIntent,
    stamp: InteractionStamp,
    input_epoch: u64,
    origin: CommandOrigin,
    result: Result<QualifiedRectangle, String>,
    inbox: &mut ViewportCommandInbox,
    outbox: Option<&mut ViewportEventOutbox>,
) {
    match result {
        Ok(qualified) => {
            if let Some(command) = intent.operation.rectangle(qualified.targets) {
                inbox.send_rectangle(
                    origin,
                    command,
                    RectangleCommandProof {
                        source_revision: qualified.source_revision,
                        frame: qualified.frame,
                        stamp,
                        input_epoch,
                        viewport_size: Vec2::from_array(intent.viewport_size),
                        visibility: qualified.visibility,
                    },
                );
            }
        }
        Err(reason) => {
            bevy::log::warn!(target: "viewport::selection", "{reason}");
            if let Some(outbox) = outbox {
                outbox.push(
                    ViewportEventEnvelope::new(
                        None,
                        ViewportEvent::CommandRejected {
                            request_id: format!("rectangle-{sequence}"),
                            reason,
                        },
                    )
                    .for_session_only(origin.session()),
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/rectangle_transaction_tests.rs"]
pub(crate) mod tests;
