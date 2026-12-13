//! Original-owner document resolution with no Bevy/render schedule execution.

use super::{NativeError, NativeErrorKind};
use crate::api::{
    RenderServerInterface, ViewportCommandInbox, ViewportEventOutbox, ViewportTreeCommandInbox,
};
use crate::cache::warming::ProjectCacheWarmQueue;
use crate::viewport::stage::StageActivationInputLock;
use bevy::prelude::World;
use serde::{Deserialize, Serialize};
use viewport_protocol::{ViewportEvent, ViewportEventEnvelope};

const UNSTARTED: &str = "Operation was not executed: Native GPU device lost";

/// The decision applies to a single observed original-owner document revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentDecision {
    Save,
    Discard,
    Cancel,
}

/// Qualified identity of the exact document and authoring revision. A different
/// stage may restart its revision counter at zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentRevision {
    stage: (u64, u64),
    revision: u64,
    history_dirty: bool,
    history_revision: u64,
}

/// Distinct from GPU retirement and normal presentation readiness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentRecoveryStatus {
    WaitingForOperations,
    Frozen,
    DecisionRequired { revision: DocumentRevision },
    Cancelled { revision: DocumentRevision },
    Resolved,
}
impl DocumentRecoveryStatus {
    pub(super) fn is_resolved(&self) -> bool {
        matches!(self, Self::Resolved)
    }
}

#[derive(Default)]
pub(super) struct DocumentRecovery {
    discarded_revision: Option<DocumentRevision>,
    cancelled_revision: Option<DocumentRevision>,
    cache_warm: ProjectCacheWarmQueue,
}

fn operations_settled(world: &World, bus_drained: bool) -> bool {
    bus_drained
        && !world.contains_resource::<StageActivationInputLock>()
        && crate::document::stage_project::renderer_authority_released(world)
        && world
            .get_resource::<ViewportCommandInbox>()
            .is_none_or(ViewportCommandInbox::is_empty)
        && world
            .get_resource::<ViewportTreeCommandInbox>()
            .is_none_or(ViewportTreeCommandInbox::is_empty)
        && world
            .get_resource::<ViewportEventOutbox>()
            .is_none_or(ViewportEventOutbox::is_empty)
}

impl DocumentRecovery {
    pub(super) fn clear_decision(&mut self) {
        self.discarded_revision = None;
        self.cancelled_revision = None;
    }

    pub(super) fn status(&self, world: &World, drained: bool) -> DocumentRecoveryStatus {
        if !operations_settled(world, drained) {
            return DocumentRecoveryStatus::WaitingForOperations;
        }
        let Some(stage) = world.get_non_send::<usd_bevy::LiveStage>() else {
            return DocumentRecoveryStatus::Resolved;
        };
        if stage.is_authoring_frozen() {
            return DocumentRecoveryStatus::Frozen;
        }
        let changes = stage.snapshot_persisted_changes();
        let revision = changes.authoring_revision.0;
        let history_dirty = crate::api::owner_document_is_dirty(world);
        let stamp = DocumentRevision {
            stage: stage.stage_identity(),
            revision,
            history_dirty,
            history_revision: crate::api::owner_document_revision(world),
        };
        if (changes.is_empty() && !history_dirty) || self.discarded_revision == Some(stamp) {
            return DocumentRecoveryStatus::Resolved;
        }
        if self.cancelled_revision == Some(stamp) {
            return DocumentRecoveryStatus::Cancelled { revision: stamp };
        }
        DocumentRecoveryStatus::DecisionRequired { revision: stamp }
    }

    pub(super) fn resolve(
        &mut self,
        world: &mut World,
        drained: bool,
        decision: DocumentDecision,
        revision: Option<DocumentRevision>,
    ) -> Result<(), NativeError> {
        let current = match self.status(world, drained) {
            DocumentRecoveryStatus::DecisionRequired { revision }
            | DocumentRecoveryStatus::Cancelled { revision } => revision,
            DocumentRecoveryStatus::Resolved if revision.is_none() => return Ok(()),
            DocumentRecoveryStatus::Resolved => {
                return Err(NativeError::new(
                    NativeErrorKind::Retirement,
                    "Document decision no longer matches an unresolved revision",
                ));
            }
            _ => {
                return Err(NativeError::new(
                    NativeErrorKind::RecoveryBlocked,
                    "Original-owner operations or publication lease remain unresolved",
                ));
            }
        };
        if revision != Some(current) {
            return Err(NativeError::new(
                NativeErrorKind::Retirement,
                "Document revision changed; request a fresh decision",
            ));
        }
        let stamp = current;
        match decision {
            DocumentDecision::Save => {
                self.discarded_revision = None;
                self.cancelled_revision = None;
                crate::api::save_owner_document(world, &self.cache_warm).map_err(|error| {
                    NativeError::boxed_cause(
                        NativeErrorKind::Retirement,
                        "Original-owner Save failed",
                        error.into_boxed_dyn_error(),
                    )
                })?;
                self.cancelled_revision = None;
            }
            DocumentDecision::Discard => {
                // Do not mutate/clear the LiveStage while GPU retirement is unproved.
                // The authorization is revision-bound and consumed only on owner drop.
                self.discarded_revision = Some(stamp);
                self.cancelled_revision = None;
            }
            DocumentDecision::Cancel => {
                self.discarded_revision = None;
                self.cancelled_revision = Some(stamp);
            }
        }
        Ok(())
    }
}

fn rejected(request_id: String, origin: crate::api::CommandOrigin) -> ViewportEventEnvelope {
    ViewportEventEnvelope::new(
        Some(request_id.clone()),
        ViewportEvent::CommandRejected {
            request_id,
            reason: UNSTARTED.to_owned(),
        },
    )
    .for_session_only(origin.session())
}

/// Commands still in ingress queues have not begun. Emit correlated failure
/// for each; never replay or invent results for an already-started operation.
/// Existing published events are flushed first and retained by the normal mailbox.
pub(super) fn reject_unstarted(world: &mut World) -> Result<(), NativeError> {
    let bus = world
        .get_resource::<RenderServerInterface>()
        .ok_or("Missing Native application bus")?
        .shared();
    // The Native control is retired before this is called. The bus operation
    // below atomically transfers only commands still in its ingress queues.
    if let Some(mut outbox) = world.get_resource_mut::<ViewportEventOutbox>() {
        while let Some(event) = outbox.pop() {
            if let Err(error) = bus.publish_viewport_event(event.clone()) {
                outbox.push_front(event);
                if matches!(error, viewport_streaming::RenderServerPortError::QueueFull) {
                    return Ok(());
                }
                return Err(NativeError::new(
                    NativeErrorKind::RecoveryBlocked,
                    format!("Recovery event delivery failed: {error:?}"),
                ));
            }
        }
    }
    if !world.contains_resource::<ViewportEventOutbox>() {
        return Err(NativeError::new(
            NativeErrorKind::Internal,
            "Missing recovery event outbox",
        ));
    }
    let mut rejections = Vec::new();
    if let Some(mut inbox) = world.get_resource_mut::<ViewportCommandInbox>() {
        while let Some(work) = inbox.pop_qualified() {
            rejections.push(rejected(work.envelope.request_id, work.origin));
        }
    }
    if let Some(mut inbox) = world.get_resource_mut::<ViewportTreeCommandInbox>() {
        while let Some(work) = inbox.pop_qualified() {
            rejections.push(rejected(work.command.request_id().clone(), work.origin));
        }
    }
    if !rejections.is_empty() {
        let mut outbox = world.resource_mut::<ViewportEventOutbox>();
        for event in rejections {
            outbox.push(event);
        }
        // Flush these older ECS outcomes before consuming later bus commands.
        return Ok(());
    }
    bus.reject_unstarted_native_work(UNSTARTED)
        .map_err(|error| {
            NativeError::new(
                NativeErrorKind::RecoveryBlocked,
                format!("Recovery ingress rejection failed: {error:?}"),
            )
        })?;
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/app/native_document_recovery_tests.rs"]
mod tests;
