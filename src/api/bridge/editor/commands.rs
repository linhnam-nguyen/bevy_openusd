use bevy::prelude::*;
use usd_bevy::LiveStage;
use usd_model::SemanticSnapshot;
use viewport_protocol::{EditorOperation, ViewportCommand, ViewportEvent, ViewportEventEnvelope};

use super::super::convert::editor_value_to_usd;
use super::super::helpers::{
    emit_editor_completed, emit_editor_export, emit_runtime_mutation_accepted, reject,
};
use super::super::state::{EditorHistories, EditorHistoryDomain, RuntimeMutationCoordinator};
use super::boundary::validate_command;
use super::mutations::apply_runtime_mutations;
use super::save;
use crate::api::ViewportEventOutbox;
use crate::cache::{hydration::ActiveProjectCacheContext, warming::ProjectCacheWarmQueue};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SelectedTargets};
use crate::viewport::stage::SceneCacheOwnershipContext;

pub(in crate::api::bridge) struct EditorTransformSync<'a, 'w, 's> {
    pub commands: &'a mut Commands<'w, 's>,
    pub scene_index: &'a SceneAnchorIndex,
    pub prim_entities: Option<&'a usd_bevy::PrimEntities>,
    pub path_store: Option<&'a usd_bevy::PathStore>,
    pub stage_time: Option<&'a usd_bevy::route::StageTime>,
}

enum UndoRedoOutcome {
    Empty,
    AppliedAuthoring,
    AppliedTransform(String),
}

fn sync_restored_transform_to_entity(
    stage: &LiveStage,
    prim_path: &str,
    sync: &mut EditorTransformSync<'_, '_, '_>,
) {
    let Ok(sdf_path) = openusd::sdf::path(prim_path) else {
        return;
    };
    let time = sync.stage_time.map(|stage_time| stage_time.current);
    let eval = match usd_bevy::read::xform::read_local_xform_at(&stage.stage, &sdf_path, time) {
        Ok(eval) => eval,
        Err(error) => {
            log::warn!("skipping same-frame restored transform sync on {prim_path}: {error}");
            return;
        }
    };
    let restored_transform = eval.map_or(Transform::IDENTITY, |e| Transform {
        translation: Vec3::from_array(e.trs.translate),
        rotation: Quat::from_array(e.trs.rotate),
        scale: Vec3::from_array(e.trs.scale),
    });
    let residual = eval.and_then(|e| e.residual_affine);
    let full_local = eval.and_then(|e| e.full_local_affine);
    let resets = eval.is_some_and(|e| e.resets_xform_stack);

    let anchor = viewport_protocol::SceneAnchor::active_session(prim_path);
    let entity = sync.scene_index.resolve(&anchor).or_else(|| {
        sync.prim_entities
            .zip(sync.path_store)
            .and_then(|(map, paths)| map.entity(paths, prim_path))
    });
    let Some(entity) = entity else {
        return;
    };
    let Ok(mut ec) = sync.commands.get_entity(entity) else {
        return;
    };
    ec.insert(restored_transform);
    match residual {
        Some(affine) => {
            ec.insert(usd_bevy::route::xform::UsdResidualAffine(affine));
        }
        None => {
            ec.remove::<usd_bevy::route::xform::UsdResidualAffine>();
        }
    }
    match full_local {
        Some(affine) => {
            ec.insert(usd_bevy::route::xform::UsdFullLocalAffine(affine));
        }
        None => {
            ec.remove::<usd_bevy::route::xform::UsdFullLocalAffine>();
        }
    }
    if resets {
        ec.insert(usd_bevy::route::xform::UsdResetXformStack);
    } else {
        ec.remove::<usd_bevy::route::xform::UsdResetXformStack>();
    }
}

pub(in crate::api::bridge) fn apply_editor_command(
    command: ViewportCommand,
    request_id: String,
    outbox: &mut ViewportEventOutbox,
    histories: &mut EditorHistories,
    runtime_mutations: &mut RuntimeMutationCoordinator,
    semantic_snapshot: Option<&SemanticSnapshot>,
    stage: Option<&LiveStage>,
    save_stage_path: Option<&std::path::Path>,
    active_project_cache: Option<&ActiveProjectCacheContext>,
    scene_cache_owner: Option<&SceneCacheOwnershipContext>,
    cache_warm: &ProjectCacheWarmQueue,
    selected_targets: &SelectedTargets,
    mut transform_sync: EditorTransformSync<'_, '_, '_>,
) -> bool {
    let (command, request_id) = match super::super::bim::commands::try_apply_bim_command(
        command,
        request_id,
        outbox,
        histories,
        semantic_snapshot,
        stage,
        selected_targets,
    ) {
        Ok(result) => return result,
        Err(command_and_request) => command_and_request,
    };
    if let Some(stage) = stage
        && let Err(error) = validate_command(&stage.stage, &command)
    {
        reject(outbox, request_id, error);
        return true;
    }
    macro_rules! require_stage {
        () => {
            match stage {
                Some(s) if !s.is_authoring_frozen() => s,
                Some(_) => {
                    reject(
                        outbox,
                        request_id,
                        "LiveStage authoring is leased by Project publication".to_owned(),
                    );
                    return true;
                }
                None => {
                    reject(outbox, request_id, "stage is not loaded".to_owned());
                    return true;
                }
            }
        };
    }
    match command {
        ViewportCommand::DefinePrim { path, type_name } => {
            let stage = require_stage!();
            if let Err(error) = stage.with_authored(path.clone(), || {
                histories.authoring.define(&stage.stage, &path, &type_name)
            }) {
                reject(outbox, request_id, error.to_string());
                return true;
            }
            histories.record(EditorHistoryDomain::Authoring);
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::DefinePrim,
                vec![path],
                histories,
            );
        }
        ViewportCommand::RemovePrim { path } => {
            let stage = require_stage!();
            let suppression = stage.mark_authored_guard(path.clone());
            let removed = match usd_bevy::authoring::remove_prim(&stage.stage, &path) {
                Ok(r) => r,
                Err(e) => {
                    reject(outbox, request_id, e.to_string());
                    return true;
                }
            };
            if removed {
                suppression.commit();
                histories.mark_dirty();
            }
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::RemovePrim,
                removed.then_some(path).into_iter().collect(),
                histories,
            );
        }
        ViewportCommand::RenamePrim { path, new_name } => {
            let stage = require_stage!();
            if let Err(e) = stage.with_authored(path.clone(), || {
                histories.authoring.rename(&stage.stage, &path, &new_name)
            }) {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            histories.record(EditorHistoryDomain::Authoring);
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::RenamePrim,
                vec![path],
                histories,
            );
        }
        ViewportCommand::ReparentPrim { path, new_parent } => {
            let stage = require_stage!();
            if let Err(e) = stage.with_authored(path.clone(), || {
                histories
                    .authoring
                    .reparent(&stage.stage, &path, &new_parent)
            }) {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            histories.record(EditorHistoryDomain::Authoring);
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::ReparentPrim,
                vec![path, new_parent],
                histories,
            );
        }
        ViewportCommand::MovePrim { old_path, new_path } => {
            let stage = require_stage!();
            if let Err(e) = stage.with_authored(old_path.clone(), || {
                usd_bevy::authoring::move_prim(&stage.stage, &old_path, &new_path)
            }) {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            histories.mark_dirty();
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::MovePrim,
                vec![old_path, new_path],
                histories,
            );
        }
        ViewportCommand::SetAttribute {
            prim_path,
            name,
            type_name,
            value,
        } => {
            let stage = require_stage!();
            let value = match editor_value_to_usd(&type_name, &value) {
                Ok(v) => v,
                Err(e) => {
                    reject(outbox, request_id, e);
                    return true;
                }
            };
            // This command edits USD only. The live projection must consume
            // its notice to update geometry, masks, and dependent prototypes.
            if let Err(e) =
                histories
                    .authoring
                    .set_attr(&stage.stage, &prim_path, &name, &type_name, value)
            {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            histories.record(EditorHistoryDomain::Authoring);
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::SetAttribute,
                vec![format!("{prim_path}.{name}")],
                histories,
            );
        }
        ViewportCommand::ClearAttribute { prim_path, name } => {
            let stage = require_stage!();
            if let Err(e) = stage.with_authored(prim_path.clone(), || {
                usd_bevy::authoring::clear_attribute(&stage.stage, &prim_path, &name)
            }) {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            histories.mark_dirty();
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::ClearAttribute,
                vec![format!("{prim_path}.{name}")],
                histories,
            );
        }
        ViewportCommand::SetTransform {
            prim_path,
            translation,
            rotation,
            scale,
        } => {
            let stage = require_stage!();
            let transform = Transform {
                translation: Vec3::from_array(translation),
                rotation: Quat::from_array(rotation),
                scale: Vec3::from_array(scale),
            };
            if let Err(e) = stage.with_authored(prim_path.clone(), || {
                histories
                    .transforms
                    .author(&stage.stage, &prim_path, transform)
            }) {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            histories.record(EditorHistoryDomain::Transform);
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::SetTransform,
                vec![prim_path],
                histories,
            );
        }
        ViewportCommand::LoadPayload { prim_path } => {
            let stage = require_stage!();
            if !usd_bevy::authoring::prim_exists(&stage.stage, &prim_path) {
                reject(
                    outbox,
                    request_id,
                    format!("prim {prim_path} does not exist"),
                );
                return true;
            }
            if let Err(err) = stage.load_payload(&prim_path) {
                reject(
                    outbox,
                    request_id,
                    format!("failed to load payload for {prim_path}: {err:#}"),
                );
                return true;
            }
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::LoadPayload,
                vec![prim_path],
                histories,
            );
        }
        ViewportCommand::UnloadPayload { prim_path } => {
            let stage = require_stage!();
            if !usd_bevy::authoring::prim_exists(&stage.stage, &prim_path) {
                reject(
                    outbox,
                    request_id,
                    format!("prim {prim_path} does not exist"),
                );
                return true;
            }
            if let Err(err) = stage.unload_payload(&prim_path) {
                reject(
                    outbox,
                    request_id,
                    format!("failed to unload payload for {prim_path}: {err:#}"),
                );
                return true;
            }
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::UnloadPayload,
                vec![prim_path],
                histories,
            );
        }
        ViewportCommand::UndoEditor => {
            let stage = require_stage!();
            let Some(domain) = histories.undo_domains.pop() else {
                reject(outbox, request_id, "editor history is empty".to_owned());
                return true;
            };
            let result =
                match domain {
                    EditorHistoryDomain::Authoring => {
                        histories.authoring.undo(&stage.stage).map(|applied| {
                            if applied {
                                UndoRedoOutcome::AppliedAuthoring
                            } else {
                                UndoRedoOutcome::Empty
                            }
                        })
                    }
                    EditorHistoryDomain::Transform => histories
                        .transforms
                        .undo_prim(&stage.stage)
                        .map(|prim| match prim {
                            Some(prim_path) => UndoRedoOutcome::AppliedTransform(prim_path),
                            None => UndoRedoOutcome::Empty,
                        }),
                };
            match result {
                Ok(UndoRedoOutcome::AppliedAuthoring) => {
                    histories.record_undo(domain);
                    emit_editor_completed(
                        outbox,
                        request_id,
                        EditorOperation::Undo,
                        Vec::new(),
                        histories,
                    );
                }
                Ok(UndoRedoOutcome::AppliedTransform(prim_path)) => {
                    sync_restored_transform_to_entity(stage, &prim_path, &mut transform_sync);
                    histories.record_undo(domain);
                    emit_editor_completed(
                        outbox,
                        request_id,
                        EditorOperation::Undo,
                        Vec::new(),
                        histories,
                    );
                }
                Ok(UndoRedoOutcome::Empty) => {
                    reject(outbox, request_id, "editor history is empty".to_owned())
                }
                Err(e) => {
                    histories.undo_domains.push(domain);
                    reject(outbox, request_id, e.to_string());
                }
            }
        }
        ViewportCommand::RedoEditor => {
            let stage = require_stage!();
            let Some(domain) = histories.redo_domains.pop() else {
                reject(
                    outbox,
                    request_id,
                    "editor redo history is empty".to_owned(),
                );
                return true;
            };
            let result =
                match domain {
                    EditorHistoryDomain::Authoring => {
                        histories.authoring.redo(&stage.stage).map(|applied| {
                            if applied {
                                UndoRedoOutcome::AppliedAuthoring
                            } else {
                                UndoRedoOutcome::Empty
                            }
                        })
                    }
                    EditorHistoryDomain::Transform => histories
                        .transforms
                        .redo_prim(&stage.stage)
                        .map(|prim| match prim {
                            Some(prim_path) => UndoRedoOutcome::AppliedTransform(prim_path),
                            None => UndoRedoOutcome::Empty,
                        }),
                };
            match result {
                Ok(UndoRedoOutcome::AppliedAuthoring) => {
                    histories.record_redo(domain);
                    emit_editor_completed(
                        outbox,
                        request_id,
                        EditorOperation::Redo,
                        Vec::new(),
                        histories,
                    );
                }
                Ok(UndoRedoOutcome::AppliedTransform(prim_path)) => {
                    sync_restored_transform_to_entity(stage, &prim_path, &mut transform_sync);
                    histories.record_redo(domain);
                    emit_editor_completed(
                        outbox,
                        request_id,
                        EditorOperation::Redo,
                        Vec::new(),
                        histories,
                    );
                }
                Ok(UndoRedoOutcome::Empty) => reject(
                    outbox,
                    request_id,
                    "editor redo history is empty".to_owned(),
                ),
                Err(e) => {
                    histories.redo_domains.push(domain);
                    reject(outbox, request_id, e.to_string());
                }
            }
        }
        ViewportCommand::SaveStageAs { filename } => {
            save::save_stage_as(
                request_id,
                outbox,
                histories,
                stage,
                &filename,
                active_project_cache,
                scene_cache_owner,
                cache_warm,
            );
        }
        ViewportCommand::SaveStage => {
            save::save_current_stage(
                request_id,
                outbox,
                histories,
                stage,
                save_stage_path,
                active_project_cache,
                scene_cache_owner,
                cache_warm,
            );
        }
        ViewportCommand::ExportStage => {
            let stage = require_stage!();
            let content = match usd_bevy::authoring::export_stage_string(&stage.stage) {
                Ok(c) => c,
                Err(e) => {
                    reject(outbox, request_id, e.to_string());
                    return true;
                }
            };
            emit_editor_export(outbox, &request_id, &content);
            emit_editor_completed(
                outbox,
                request_id,
                EditorOperation::ExportStage,
                Vec::new(),
                histories,
            );
        }
        ViewportCommand::ApplyRuntimeMutationBatch { batch } => {
            let stage = require_stage!();
            if let Err(e) = batch.validate() {
                reject(outbox, request_id, e.to_string());
                return true;
            }
            if let Err(e) = runtime_mutations.admit(stage, &batch) {
                reject(outbox, request_id, e);
                return true;
            }
            let changed_paths = match apply_runtime_mutations(stage, histories, &batch) {
                Ok(p) => p,
                Err(e) => {
                    reject(outbox, request_id, e);
                    return true;
                }
            };
            runtime_mutations.record(&batch);
            emit_runtime_mutation_accepted(outbox, request_id, &batch, changed_paths, histories);
        }
        ViewportCommand::QueryPrim { prim_path } => {
            let stage = require_stage!();
            outbox.push(ViewportEventEnvelope::new(
                Some(request_id),
                ViewportEvent::EditorPrimState {
                    prim: viewport_protocol::EditorPrimReadModel {
                        prim_path: prim_path.clone(),
                        exists: usd_bevy::authoring::prim_exists(&stage.stage, &prim_path),
                    },
                },
            ));
        }
        // All other commands are handled by apply_viewport_commands.
        _ => return false,
    }
    true
}
