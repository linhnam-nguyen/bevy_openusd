//! Trusted local launcher protocol for an owner-qualified workspace handoff.
//! No renderer authority is conveyed by a marker: the target must acquire
//! the ordinary workspace lease. Network peers cannot submit these requests.
use std::{fs, io::{self, Write}, path::PathBuf};
use bevy::prelude::World;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode { Native, Remote }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request { pub id: String, pub source: Mode, pub target: Mode }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome { pub id: String, pub released: bool, pub reason: Option<String> }

fn directory() -> io::Result<PathBuf> {
    let dir = std::env::var_os("USDHUB_HANDOFF_DIR")
        .map(PathBuf::from).ok_or_else(|| io::Error::other("Start through the managed launcher"))?;
    if !dir.is_dir() { return Err(io::Error::other("Launcher handoff directory is unavailable")); }
    Ok(dir)
}
pub(super) fn read<T: serde::de::DeserializeOwned>(name: &str) -> io::Result<Option<T>> {
    match fs::read(directory()?.join(name)) {
        Ok(data) => serde_json::from_slice(&data).map(Some).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
pub(super) fn write<T: Serialize>(name: &str, value: &T) -> io::Result<()> {
    let dir = directory()?;
    let temporary = dir.join(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    // Only one trusted sender per file. Refuse an unexpected prior result.
    let destination = dir.join(name);
    if destination.exists() {
        let _ = fs::remove_file(&temporary);
        return Err(io::Error::other("Previous handoff must be consumed by the launcher"));
    }
    fs::rename(&temporary, destination)
}
pub fn request(source: Mode, target: Mode) -> io::Result<Request> {
    if source == target { return Err(io::Error::other("No mode change")); }
    if let Some(previous) = read::<Request>("request.json")? {
        let resolved = outcome(&previous)?.filter(|outcome| !outcome.released)
            .ok_or_else(|| io::Error::other("Previous handoff is unresolved or released"))?;
        if previous.source != source || resolved.id != previous.id
            || directory()?.join("sealed.json").exists() {
            return Err(io::Error::other("Previous handoff cannot be replaced"));
        }
        fs::remove_file(directory()?.join("request.json"))?;
        fs::remove_file(directory()?.join("outcome.json"))?;
    }
    let request = Request { id: uuid::Uuid::new_v4().to_string(), source, target };
    write("request.json", &request)?;
    Ok(request)
}
pub fn pending(source: Mode) -> io::Result<Option<Request>> {
    let Some(request): Option<Request> = read("request.json")? else { return Ok(None); };
    if request.source != source || request.target == source || uuid::Uuid::parse_str(&request.id).is_err() {
        return Err(io::Error::other("Invalid launcher handoff request"));
    }
    if outcome(&request)?.is_some() { return Ok(None); }
    Ok(Some(request))
}
pub fn outcome(request: &Request) -> io::Result<Option<Outcome>> {
    let value: Option<Outcome> = read("outcome.json")?;
    match value {
        Some(value) if value.id == request.id => Ok(Some(value)),
        Some(_) => Err(io::Error::other("Mismatched launcher outcome")),
        None => Ok(None),
    }
}
pub fn finish(request: &Request, released: bool, reason: Option<String>) -> io::Result<()> {
    write("outcome.json", &Outcome { id: request.id.clone(), released, reason })
}
/// Renderer readiness alone cannot commit a mode change. The target host
/// must validate a frontend session belonging to this exact launcher run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RendererReceipt {
    pub launch_id: String,
    pub transition_id: Option<String>,
    pub mode: Mode,
    pub owner_pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ControllerReceipt {
    renderer: RendererReceipt,
    session: Option<String>,
}

/// The only supported target identity is the UUID of the source handoff.
pub fn target_transition() -> io::Result<Option<String>> {
    let Some(value) = std::env::var_os("USDHUB_HANDOFF_TARGET") else { return Ok(None); };
    let value = value.into_string().map_err(|_| io::Error::other("Invalid target transition identity"))?;
    uuid::Uuid::parse_str(&value).map_err(io::Error::other)?;
    Ok(Some(value))
}

/// Local capability used only while the managed target is uncommitted.
pub fn target_client_identity() -> io::Result<Option<String>> {
    if target_transition()?.is_none() { return Ok(None); }
    Ok(Some(format!("managed-target-{}", launch_id()?)))
}

pub(crate) fn prepare_remote_target(bus: &viewport_streaming::RenderServerInterface) -> io::Result<()> {
    if let Some(identity) = target_client_identity()? {
        bus.begin_target_restoration(identity, target_activation()?)
            .map_err(|error| io::Error::other(format!("Configure target ingress: {error:?}")))?;
    }
    Ok(())
}

/// The preference file is the durable commit record used by the supervisor.
/// The Remote owner independently verifies its own PID and exact launch.
pub(crate) fn remote_target_committed() -> io::Result<bool> {
    let Some(transition) = target_transition()? else { return Ok(false); };
    let registry = std::env::var_os("USDHUB_PROJECT_WORKSPACE_REGISTRY").map(PathBuf::from)
        .ok_or_else(|| io::Error::other("Missing target workspace registry"))?;
    let path = registry.parent().ok_or_else(|| io::Error::other("Invalid target workspace registry"))?.join("viewport_mode.json");
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let value: serde_json::Value = serde_json::from_slice(&data).map_err(io::Error::other)?;
    let launch = launch_id()?;
    Ok(value["mode"].as_str() == Some("remote") && value["launch_id"].as_str() == Some(launch.as_str())
        && value["transition_id"].as_str() == Some(transition.as_str())
        && value["owner_pid"].as_u64() == Some(u64::from(std::process::id()))
        && value["session"].as_str().is_some_and(|session| !session.trim().is_empty()))
}

pub fn launch_id() -> io::Result<String> {
    let dir = directory()?;
    let id = dir.file_name().and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("Missing launcher run identity"))?;
    uuid::Uuid::parse_str(id).map_err(io::Error::other)?;
    Ok(id.to_owned())
}

fn renderer_receipt(mode: Mode) -> io::Result<RendererReceipt> {
    Ok(RendererReceipt { launch_id: launch_id()?, transition_id: target_transition()?,
        mode, owner_pid: std::process::id() })
}

pub fn ready(mode: Mode) -> io::Result<()> {
    let receipt = renderer_receipt(mode)?;
    if read::<RendererReceipt>("ready.json")?.as_ref() == Some(&receipt) { return Ok(()); }
    write("ready.json", &receipt)
}

/// A Remote handshake must have been established by the actual target renderer.
/// The application bus publishes the controller identity, not a caller-supplied
/// filesystem path. A disconnect invalidates the controller receipt.
pub(crate) fn controller_ready(session: Option<&viewport_protocol::SessionId>) -> io::Result<()> {
    let receipt = ControllerReceipt { renderer: renderer_receipt(Mode::Remote)?,
        session: session.map(|id| id.0.clone()) };
    replace("controller.json", &receipt)
}

pub fn frontend_ready(mode: Mode, session: &str) -> io::Result<RendererReceipt> {
    if session.trim().is_empty() { return Err(io::Error::other("Missing session identity")); }
    let receipt: RendererReceipt = read("ready.json")?.ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "Target renderer has not announced readiness"))?;
    if receipt.launch_id != launch_id()? || receipt.transition_id != target_transition()?
        || receipt.mode != mode || receipt.owner_pid == 0 {
        return Err(io::Error::other("Renderer readiness belongs to another launch"));
    }
    match mode {
        Mode::Native if receipt.owner_pid != std::process::id() =>
            return Err(io::Error::other("Native readiness belongs to another process")),
        Mode::Remote => {
            let controller: ControllerReceipt = read("controller.json")?
                .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "Target controller handshake has not completed"))?;
            if controller.renderer != receipt {
                return Err(io::Error::other("Remote controller receipt belongs to another owner"));
            }
            if controller.session.as_deref() != Some(session) {
                // A reconnect may not have reached the owner loop yet. No
                // preference may be written until this exact session is present.
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "Remote frontend session not yet confirmed by target owner"));
            }
        }
        _ => {}
    }
    if !workspace::restoration_ready(mode)? { return Err(io::Error::new(io::ErrorKind::WouldBlock, "Workspace restoration not yet verified")); }
    Ok(receipt)
}

pub(super) fn replace<T: Serialize>(name: &str, value: &T) -> io::Result<()> {
    let dir = directory()?;
    let temporary = dir.join(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, dir.join(name))
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result
}
pub(crate) fn mark_sealed(request: &Request) -> io::Result<()> { write("sealed.json", request) }
pub(crate) fn sealed_remote_request() -> io::Result<Option<Request>> {
    let Some(sealed): Option<Request> = read("sealed.json")? else { return Ok(None); };
    Ok(pending(Mode::Remote)?.filter(|pending| pending == &sealed))
}
/// Require no deferred authority or unreconciled owner-side work.
pub(crate) fn workspace_quiescent(world: &World) -> bool {
    !world.contains_resource::<crate::viewport::stage::StageActivationInputLock>()
        && crate::document::stage_project::renderer_authority_released(world)
        && world.get_resource::<crate::api::ViewportCommandInbox>().is_none_or(crate::api::ViewportCommandInbox::is_empty)
        && world.get_resource::<crate::api::ViewportTreeCommandInbox>().is_none_or(crate::api::ViewportTreeCommandInbox::is_empty)
        && world.get_resource::<crate::api::ViewportEventOutbox>().is_none_or(crate::api::ViewportEventOutbox::is_empty)
}

/// Compatibility for callers that intentionally require an empty workspace.
pub(crate) fn workspace_empty(world: &World) -> bool {
    workspace_quiescent(world) && world.get_non_send::<usd_bevy::LiveStage>().is_none()
        && world.get_resource::<crate::viewport::stage::StageInfo>().is_none_or(|s| s.activation_generation == 0)
}

mod workspace;
pub use workspace::target_activation;
pub(crate) use workspace::{capture, advance_restoration, restoration_ready, validate_source_capture};

mod remote;
pub use remote::{remote_document_request, submit_remote_document_decision};
pub(crate) use remote::resolve_remote_handoff;

/// Startup rollback is a separate transaction. It cannot consume the source
/// restoration descriptor or manufacture proof that a target owner is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TargetAbort { launch_id: String, transition_id: String, mode: Mode }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TargetRelease { abort: TargetAbort, owner_pid: u32 }

pub fn request_target_abort(mode: Mode) -> io::Result<()> {
    let transition_id = target_transition()?.ok_or_else(|| io::Error::other("No managed target transition"))?;
    let abort = TargetAbort { launch_id: launch_id()?, transition_id, mode };
    if let Some(existing) = read::<TargetAbort>("target-abort.json")? {
        return if existing == abort { Ok(()) } else { Err(io::Error::other("Mismatched target abort")) };
    }
    write("target-abort.json", &abort)
}
pub fn target_abort_requested(mode: Mode) -> io::Result<bool> {
    let Some(abort): Option<TargetAbort> = read("target-abort.json")? else { return Ok(false); };
    Ok(abort.mode == mode && abort.launch_id == launch_id()? && Some(abort.transition_id) == target_transition()?)
}
pub(crate) fn seal_target_abort(mode: Mode) -> io::Result<()> {
    if !target_abort_requested(mode)? { return Err(io::Error::other("No matching target abort")); }
    let abort: TargetAbort = read("target-abort.json")?.ok_or_else(|| io::Error::other("Missing target abort"))?;
    write("target-abort-sealed.json", &abort)
}
pub(crate) fn target_abort_sealed(mode: Mode) -> io::Result<bool> {
    if !target_abort_requested(mode)? { return Ok(false); }
    Ok(read::<TargetAbort>("target-abort-sealed.json")? == read::<TargetAbort>("target-abort.json")?)
}
/// Called only after normal owner destruction and workspace lease release.
/// No ready receipt or failure status alone qualifies target release.
pub fn finish_target_abort(mode: Mode) -> io::Result<()> {
    if !target_abort_requested(mode)? { return Err(io::Error::other("No matching target abort")); }
    let abort = read::<TargetAbort>("target-abort.json")?.ok_or_else(|| io::Error::other("Missing target abort"))?;
    let release = TargetRelease { abort, owner_pid: std::process::id() };
    write("target-released.json", &release)
}
/// A receipt for an exact managed target that never acquired the workspace
/// lease. Call only at the failed acquisition boundary, before GPU creation.
pub(crate) fn record_preownership_failure(mode: Mode) -> io::Result<()> {
    let Some(transition_id) = target_transition()? else { return Ok(()); };
    let receipt = RendererReceipt { launch_id: launch_id()?, transition_id: Some(transition_id), mode, owner_pid: std::process::id() };
    write("target-never-owned.json", &receipt)
}

pub fn target_never_owned(mode: Mode) -> io::Result<bool> {
    let Some(transition_id) = target_transition()? else { return Ok(false); };
    let Some(receipt): Option<RendererReceipt> = read("target-never-owned.json")? else { return Ok(false); };
    Ok(receipt.mode == mode && receipt.launch_id == launch_id()? && receipt.transition_id == Some(transition_id)
        && receipt.owner_pid != 0 && read::<RendererReceipt>("ready.json")?.is_none())
}

pub fn target_release_confirmed(mode: Mode) -> io::Result<bool> {
    if !target_abort_requested(mode)? { return Ok(false); }
    if target_never_owned(mode)? { return Ok(true); }
    let Some(release): Option<TargetRelease> = read("target-released.json")? else { return Ok(false); };
    let receipt: RendererReceipt = read("ready.json")?.ok_or_else(|| io::Error::other("Missing target renderer identity"))?;
    Ok(Some(release.abort.clone()) == read::<TargetAbort>("target-abort.json")? && release.owner_pid == receipt.owner_pid
        && receipt.mode == mode && receipt.launch_id == release.abort.launch_id && receipt.transition_id == Some(release.abort.transition_id))
}
