//! Exclusive Section Box manipulation lease and cancellation baseline.

use bevy::prelude::*;
use viewport_protocol::viewport::interaction::{ActiveInteractionTool, InteractionToolKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ToolScope {
    pub(crate) stage: u64,
    pub(crate) scene: u64,
    pub(crate) selection: u64,
    pub(crate) stream: u64,
}

use crate::viewport::navigation::section_box::{
    SectionBoxClipPlanes, SectionBoxPoseAuthority, SectionBoxState,
};
use crate::viewport::navigation::selection::hover::PickViewStamp;
use crate::viewport::presentation::queues::CommandOrigin;

#[derive(Clone, Copy)]
pub(super) struct AdmittedDrag {
    // Original press identity, not the current invocation-authority revision.
    pub(super) gesture_revision: u64,
    pub(super) press_view_revision: u64,
    pub(super) camera_view: PickViewStamp,
    pub(super) target: Entity,
    pub(super) viewport_size: Vec2,
    pub(super) stream_generation: u64,
    pub(super) scale_factor: f32,
    pub(super) last_position: Vec2,
}

pub(super) struct SectionTool {
    pub(super) identity: ActiveInteractionTool,
    pub(super) explicit: bool,
    pub(super) origin: CommandOrigin,
    pub(super) input_epoch: Option<u64>,
    pub(super) scope: ToolScope,
    pub(super) drag: Option<AdmittedDrag>,
    bounds_generation: u64,
    transform: Transform,
    pose_authority: SectionBoxPoseAuthority,
}

impl SectionTool {
    pub(super) fn begin(
        token: u64,
        explicit: bool,
        origin: CommandOrigin,
        input_epoch: Option<u64>,
        scope: ToolScope,
        section: &SectionBoxState,
    ) -> Self {
        Self {
            identity: ActiveInteractionTool {
                token,
                kind: InteractionToolKind::SectionManipulation,
            },
            explicit,
            origin,
            input_epoch,
            scope,
            drag: None,
            bounds_generation: section.bounds_context_generation,
            transform: section.transform,
            pose_authority: section.pose_authority,
        }
    }

    pub(super) fn current(&self, section: &SectionBoxState) -> bool {
        section.enabled
            && section.visible
            && self.bounds_generation == section.bounds_context_generation
    }

    pub(super) fn rollback(self, section: &mut SectionBoxState) {
        if self.current(section) {
            let changed = section.transform != self.transform;
            section.transform = self.transform;
            section.clip_planes = SectionBoxClipPlanes::from_transform(self.transform);
            section.pose_authority = self.pose_authority;
            if changed {
                section.revision = section.revision.saturating_add(1);
            }
        }
        section.face_drag = None;
    }
}
