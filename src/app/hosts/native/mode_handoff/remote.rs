//! Remote source owner: seal ingress, resolve dirty edits on the same World,
//! and publish release only through the existing runner/lease boundary.
use std::{io, thread, time::{Duration, Instant}};
use bevy::prelude::World;
use serde::{Deserialize, Serialize};
use super::{Request, read, write, capture, mark_sealed};
use crate::app::hosts::native::{DocumentDecision, DocumentRevision, DocumentRecoveryStatus, document_recovery::DocumentRecovery};
use crate::api::RenderServerInterface;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDocumentRequest { pub handoff_id: String, pub revision: DocumentRevision }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RemoteDocumentDecision { request: RemoteDocumentRequest, decision: DocumentDecision }
fn request_name(id: &str) -> String { format!("document-{id}.json") }
fn decision_name(id: &str) -> String { format!("decision-{id}.json") }
pub fn remote_document_request(request: &Request) -> io::Result<Option<RemoteDocumentRequest>> {
    let value: Option<RemoteDocumentRequest> = read(&request_name(&request.id))?;
    if value.as_ref().is_some_and(|value| value.handoff_id != request.id) { return Err(io::Error::other("Mismatched remote document request")); }
    Ok(value)
}
pub fn submit_remote_document_decision(request: &Request, document: RemoteDocumentRequest, decision: DocumentDecision) -> io::Result<()> {
    if super::outcome(request)?.is_some() { return Err(io::Error::other("Remote mode switch already resolved")); }
    if remote_document_request(request)?.as_ref() != Some(&document) { return Err(io::Error::other("Stale remote document decision")); }
    write(&decision_name(&request.id), &RemoteDocumentDecision { request: document, decision })
}
/// Called after an ordinary update; while the gate is sealed this function
/// never executes any application schedule. A Cancel or Save failure releases
/// the temporary admission fence and leaves the original owner in place.
pub(crate) fn resolve_remote_handoff(world: &mut World, request: &Request) -> io::Result<bool> {
    if !super::workspace_quiescent(world) { return Ok(false); }
    let bus = world.get_resource::<RenderServerInterface>().ok_or_else(|| io::Error::other("Remote application bus unavailable"))?.shared();
    if !bus.try_seal_idle_handoff().map_err(|error| io::Error::other(format!("Seal Remote admission: {error:?}")))? { return Ok(false); }
    let result = (|| {
        // Preflight exact workspace identity before presenting a decision.
        capture(world, request)?;
        let mut recovery = DocumentRecovery::default();
        let status = recovery.status(world, true);
        match status {
            DocumentRecoveryStatus::Resolved => {},
            DocumentRecoveryStatus::DecisionRequired { revision } => {
                let prompt = RemoteDocumentRequest { handoff_id: request.id.clone(), revision };
                write(&request_name(&request.id), &prompt)?;
                // A lost host callback or failed publication must never hold
                // the healthy source indefinitely. Timeout cancels this exact
                // transaction; no document is changed and the caller unseals.
                let deadline = Instant::now() + Duration::from_secs(120);
                let decision = loop {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut,
                            "Remote document decision expired; original owner retained. Retry the mode switch."));
                    }
                    if let Some(decision) = read::<RemoteDocumentDecision>(&decision_name(&request.id))? {
                        if decision.request != prompt { return Err(io::Error::other("Remote document decision does not match the retained revision")); }
                        break decision.decision;
                    }
                    thread::sleep(Duration::from_millis(100));
                };
                recovery.resolve(world, true, decision, Some(revision)).map_err(io::Error::other)?;
                if decision == DocumentDecision::Cancel { return Err(io::Error::other("Remote mode switch cancelled; original document retained")); }
                if !recovery.status(world, true).is_resolved() { return Err(io::Error::other("Remote document decision remains unresolved")); }
            }
            _ => return Err(io::Error::other("Remote document has pending operations or a publication lease")),
        }
        capture(world, request)?;
        mark_sealed(request)?;
        Ok(true)
    })();
    if !matches!(&result, Ok(true)) {
        bus.cancel_idle_handoff().map_err(|error| io::Error::other(format!("Release Remote admission fence: {error:?}")))?;
    }
    result
}
