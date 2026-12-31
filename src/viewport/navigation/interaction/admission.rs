//! Existing commands share the exclusive-tool admission boundary.

use bevy::{ecs::system::SystemParam, prelude::*};
use viewport_protocol::{SessionId, ViewportCommand};

/// The same native endpoint the trusted owner already uses; no second registry.
#[derive(Resource)]
pub(crate) struct NativeInteractionController(pub(crate) crate::app::hosts::native::NativeControl);

#[derive(SystemParam)]
pub(crate) struct ControllerAuthority<'w> {
    native: Option<Res<'w, NativeInteractionController>>,
    native_host: Option<Res<'w, crate::app::hosts::native::NativePresentation>>,
    remote: Option<Res<'w, crate::api::RenderServerInterface>>,
}

/// Holds the transport's retirement fence through one synchronous effect.
pub(crate) struct ControllerEffectPermit<'a> {
    _permit: Option<viewport_streaming::application::ControllerExecutionPermit<'a>>,
}

impl ControllerAuthority<'_> {
    pub(crate) fn acquire(
        &self,
        origin: &crate::viewport::presentation::queues::CommandOrigin,
    ) -> Result<ControllerEffectPermit<'_>, &'static str> {
        let Some(session) = origin.session() else {
            return Ok(ControllerEffectPermit { _permit: None });
        };
        let rejected = "Viewport action origin is no longer the current controller";
        let permit = if self.native_host.is_some() {
            self.native
                .as_deref()
                .ok_or(rejected)?
                .0
                .controller_execution(session)
        } else {
            self.remote
                .as_deref()
                .ok_or(rejected)?
                .current_controller_execution(session)
        }
        .map_err(|_| rejected)?;
        Ok(ControllerEffectPermit {
            _permit: Some(permit),
        })
    }

    pub(crate) fn is_current(&self, session: Option<&SessionId>) -> bool {
        let Some(session) = session else {
            // No wire identity: trusted in-process command ingress only.
            return true;
        };
        if self.native_host.is_some() {
            return self
                .native
                .as_ref()
                .is_some_and(|native| native.0.authorizes_interaction(session));
        }
        self.remote
            .as_ref()
            .is_some_and(|remote| remote.current_controller_execution(session).is_ok())
    }
}

/// Presentation and interaction commands need live controller authority.
/// Read-only queries and the separate accepted document-authoring workflow
/// retain their existing contract. Unknown future commands fail closed.
pub(crate) fn requires_current_controller(command: &ViewportCommand) -> bool {
    use ViewportCommand::*;
    !matches!(
        command,
        RequestSnapshot
            | RequestBimClassificationFieldCatalogue { .. }
            | RequestSceneChildren { .. }
            | SearchScene { .. }
            | SearchBim { .. }
            | RequestBimProperties
            | RequestBimPropertyProvenance { .. }
            | RequestHierarchyChildren { .. }
            | SearchHierarchy { .. }
            | QueryPrim { .. }
            | DefinePrim { .. }
            | RemovePrim { .. }
            | RenamePrim { .. }
            | ReparentPrim { .. }
            | MovePrim { .. }
            | SetAttribute { .. }
            | EditBimProperty { .. }
            | EditBimProperties { .. }
            | ApplyBimReplacementBatch { .. }
            | ClearAttribute { .. }
            | SetTransform { .. }
            | UndoEditor
            | RedoEditor
            | SaveStage
            | SaveStageAs { .. }
            | ExportStage
            | ApplyRuntimeMutationBatch { .. }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandAdmission {
    Allow,
    CancelTool,
    Reject,
}

pub(crate) fn command_admission(command: &ViewportCommand, tool_active: bool) -> CommandAdmission {
    use CommandAdmission::*;
    use ViewportCommand::*;
    if !tool_active {
        return Allow;
    }
    match command {
        RequestSnapshot
        | RequestBimClassificationFieldCatalogue { .. }
        | RequestSceneChildren { .. }
        | SearchScene { .. }
        | SearchBim { .. }
        | RequestBimProperties
        | RequestBimPropertyProvenance { .. }
        | RequestHierarchyChildren { .. }
        | SearchHierarchy { .. }
        | SetGroundGridOrigin { .. }
        | SetEnvironmentSettings { .. }
        | SetLightIntensity { .. }
        | SetPrimMarkerBias { .. }
        | SetImportRepositionTransform { .. }
        | SetImportRepositionPivotMode { .. }
        | SetImportRepositionSubMode { .. }
        | SetImportRepositionSnapIncrements { .. }
        | ResetImportReposition
        | ApplyImportReposition
        | CancelImportReposition => Allow,
        SetOverlay { overlay, .. }
            if !matches!(overlay, viewport_protocol::OverlayKind::Wireframe) =>
        {
            Allow
        }
        // Selection presentation includes gizmo size, and wireframe changes
        // geometry presentation; both stay fenced while the lease is active.
        ReloadSession
        | SetSectionBox { enabled: false }
        | BeginImportReposition { .. }
        | SetHierarchySource { .. } => CancelTool,
        // New commands default to reject during a lease until explicitly
        // classified. Do not bypass the tool through a legacy presenter.
        _ => Reject,
    }
}
