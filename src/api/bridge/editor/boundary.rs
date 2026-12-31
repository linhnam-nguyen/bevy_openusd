//! Authoring policy for composed Project Model boundaries.

use openusd::{usd::Stage, vt::Value};
use usd_project::ModelId;
use viewport_protocol::{RuntimeMutation, ViewportCommand};

use crate::project::scene::members::placement::{
    is_eligible_movable_import_root, root_layer_custom_data,
};

const MODEL_ID_METADATA: &str = "usdhub:modelId";
const TARGET_KIND_METADATA: &str = "usdhub:targetKind";
const TARGET_ID_METADATA: &str = "usdhub:targetId";

#[derive(Clone, Copy, Eq, PartialEq)]
enum ModelMemberRootPolicy {
    Allow,
    Reject,
}

pub(super) fn validate_command(stage: &Stage, command: &ViewportCommand) -> Result<(), String> {
    match command {
        ViewportCommand::DefinePrim { path, .. }
        | ViewportCommand::RemovePrim { path }
        | ViewportCommand::RenamePrim { path, .. }
        | ViewportCommand::SetVariantSelection {
            prim_path: path, ..
        } => reject_if_model_source(stage, path, ModelMemberRootPolicy::Reject),
        ViewportCommand::ReparentPrim { path, new_parent } => {
            reject_if_model_source(stage, path, ModelMemberRootPolicy::Reject)?;
            reject_if_model_source(stage, new_parent, ModelMemberRootPolicy::Reject)
        }
        ViewportCommand::MovePrim { old_path, new_path } => {
            reject_if_model_source(stage, old_path, ModelMemberRootPolicy::Reject)?;
            reject_if_model_source(stage, new_path, ModelMemberRootPolicy::Reject)
        }
        ViewportCommand::SetAttribute { prim_path, .. }
        | ViewportCommand::ClearAttribute { prim_path, .. }
        | ViewportCommand::SetTransform { prim_path, .. } => {
            reject_if_model_source(stage, prim_path, ModelMemberRootPolicy::Allow)
        }
        ViewportCommand::ApplyRuntimeMutationBatch { batch } => {
            for mutation in &batch.operations {
                validate_runtime_mutation(stage, mutation)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validate that `prim_path` is an eligible Project Scene member root whose
/// project-local placement may be repositioned without touching source models.
pub(crate) fn validate_import_reposition_target(
    stage: &Stage,
    prim_path: &str,
) -> Result<(), String> {
    if !is_eligible_movable_import_root(stage, prim_path) {
        return Err(
            "Only direct Project Scene imported member roots can be repositioned".to_owned(),
        );
    }
    reject_if_model_source(stage, prim_path, ModelMemberRootPolicy::Allow)
}

fn validate_runtime_mutation(stage: &Stage, mutation: &RuntimeMutation) -> Result<(), String> {
    match mutation {
        RuntimeMutation::DefinePrim { path, .. }
        | RuntimeMutation::RemovePrim { path }
        | RuntimeMutation::RenamePrim { path, .. } => {
            reject_if_model_source(stage, path, ModelMemberRootPolicy::Reject)
        }
        RuntimeMutation::ReparentPrim { path, new_parent } => {
            reject_if_model_source(stage, path, ModelMemberRootPolicy::Reject)?;
            reject_if_model_source(stage, new_parent, ModelMemberRootPolicy::Reject)
        }
        RuntimeMutation::MovePrim { old_path, new_path } => {
            reject_if_model_source(stage, old_path, ModelMemberRootPolicy::Reject)?;
            reject_if_model_source(stage, new_path, ModelMemberRootPolicy::Reject)
        }
        RuntimeMutation::SetAttribute { prim_path, .. }
        | RuntimeMutation::ClearAttribute { prim_path, .. }
        | RuntimeMutation::SetTransform { prim_path, .. }
        | RuntimeMutation::SetVariantSelection { prim_path, .. } => {
            reject_if_model_source(stage, prim_path, ModelMemberRootPolicy::Allow)
        }
    }
}

fn has_valid_model_id(data: &openusd::vt::Dictionary) -> bool {
    data.get(MODEL_ID_METADATA)
        .and_then(Value::as_str)
        .and_then(|value| ModelId::parse(value).ok())
        .is_some()
}

fn is_model_member_metadata(data: &openusd::vt::Dictionary) -> bool {
    data.get(TARGET_KIND_METADATA).and_then(Value::as_str) == Some("model")
        && data
            .get(TARGET_ID_METADATA)
            .and_then(Value::as_str)
            .and_then(|value| ModelId::parse(value).ok())
            .is_some()
}

fn reject_if_model_source(
    stage: &Stage,
    path: &str,
    root_policy: ModelMemberRootPolicy,
) -> Result<(), String> {
    const MODEL_IMMUTABLE_ERROR: &str =
        "Model source is immutable; edit its Scene member placement instead";
    for ancestor in ancestors(path) {
        let prim = stage
            .prim(ancestor.as_str())
            .map_err(|error| error.to_string())?;
        if !prim.is_defined().map_err(|error| error.to_string())? {
            continue;
        }
        // Inspect root-layer customData first: a composed Scene member
        // referencing `/ModelRoot` merges `usdhub:modelId` into its composed
        // customData, yet the member prim itself owns project-local placement.
        if let Some(root_data) =
            root_layer_custom_data(stage, ancestor.as_str()).map_err(|error| error.to_string())?
        {
            if has_valid_model_id(&root_data) {
                return Err(MODEL_IMMUTABLE_ERROR.to_owned());
            }
            if is_model_member_metadata(&root_data) {
                if root_policy == ModelMemberRootPolicy::Allow && ancestor == path {
                    continue;
                }
                return Err(MODEL_IMMUTABLE_ERROR.to_owned());
            }
        }
        let Some(Value::Dictionary(data)) = prim
            .metadata::<Value>("customData")
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        if has_valid_model_id(&data) {
            return Err(MODEL_IMMUTABLE_ERROR.to_owned());
        }
        if is_model_member_metadata(&data)
            && (root_policy == ModelMemberRootPolicy::Reject || ancestor != path)
        {
            return Err(MODEL_IMMUTABLE_ERROR.to_owned());
        }
    }
    Ok(())
}

fn ancestors(path: &str) -> Vec<String> {
    let mut ancestors = vec!["/".to_owned()];
    let mut current = String::new();
    for component in path.split('/').filter(|component| !component.is_empty()) {
        current.push('/');
        current.push_str(component);
        ancestors.push(current.clone());
    }
    ancestors.reverse();
    ancestors
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/api/bridge/editor/boundary_tests.rs"]
mod tests;
