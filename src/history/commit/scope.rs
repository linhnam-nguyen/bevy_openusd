//! Ownership resolution, change classification, conflict detection, and
//! approval-binding fingerprinting for node-scoped commit workflows.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use project_protocol::{
    CommitScopeChangeStatus, CommitScopeConflict, CommitScopeExpansionReason, CommitScopeFileEntry,
    CommitScopeFileKind, CommitScopeNodeSelection, CommitScopePreview,
    PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::{GitRepository, Repository, RevisionId, TreeEntrySnapshot};
use usd_project::{ModelId, SceneId, SceneMemberId, SceneMemberTarget, ValidatedProjectManifest};

use super::scope_candidates::{
    CandidateFile, ScopeResolutionContext, build_model_referencers, collect_directory_candidates,
    collect_full_project_candidates, collect_scene_members_best_effort, expand_unborn_initial_tree,
    maybe_insert_candidate, resolve_scene_closure_best_effort,
    resolve_scene_descendants_best_effort,
};
use super::scope_paths::{
    ApprovalBindingInput, MANIFEST_RELATIVE_PATH, build_approval_binding,
    collect_directory_relative_paths, compute_file_hashes, compute_manifest_generation,
    is_excluded, manifest_differs_for_scope, relative_slash_path, to_slash_path,
};
use crate::document::runtime::authority::ProjectRuntimeLiveSummary;
use crate::project::storage::ProjectStorageLayout;

const SHARED_MODEL_CONFLICT_REASON: &str = "Shared model file is referenced by unselected scenes; explicit shared-file scope approval is required.";
const PARTIAL_SCENE_CONFLICT_REASON: &str = "Scene file contains other members or scene-level edits; explicit full-scene file approval is required.";
const CONFLICTED_INDEX_BLOCKED_REASON: &str =
    "Repository index contains unresolved merge conflicts; resolve conflicts before committing.";
const EMPTY_SCOPE_BLOCKED_REASON: &str = "No uncommitted changes in the selected scope.";
const HARD_CONFLICT_BLOCKED_REASON: &str =
    "Selected scope contains blocking conflicts that cannot be resolved by scope expansion.";

pub(super) struct ResolvedCommitScope {
    pub(super) preview: CommitScopePreview,
    pub(super) resolved_scenes: BTreeSet<SceneId>,
    pub(super) resolved_models: BTreeSet<ModelId>,
    pub(super) is_full_project_selection: bool,
    pub(super) active_live_scene: Option<ProjectRuntimeLiveSummary>,
    pub(super) head_revision: Option<RevisionId>,
    pub(super) current_branch: Option<String>,
    pub(super) index_fingerprint: String,
    pub(super) has_conflicted_index: bool,
}

pub(super) fn resolve_commit_scope(
    project_root: &Path,
    manifest: &ValidatedProjectManifest,
    repository: &Repository,
    selected_nodes: &[CommitScopeNodeSelection],
    live_summary: Option<ProjectRuntimeLiveSummary>,
) -> Result<ResolvedCommitScope, ProjectWriteError> {
    if selected_nodes.is_empty() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        });
    }

    let project_id = manifest.raw().project_id;
    let current_branch = repository
        .current_branch()
        .map_err(|_| repository_error())?;
    let head_revision = repository
        .head()
        .map_err(|_| repository_error())?
        .map(|revision| revision.id().clone());
    let index_snapshot = repository
        .index_snapshot()
        .map_err(|_| repository_error())?;
    let head_tree_raw = repository
        .head_tree_entries()
        .map_err(|_| repository_error())?;
    let worktree_state = repository
        .worktree_path_state()
        .map_err(|_| repository_error())?;

    let head_tree: BTreeMap<String, TreeEntrySnapshot> = head_tree_raw
        .into_iter()
        .map(|(path, entry)| (to_slash_path(&path), entry))
        .collect();
    let dirty_paths: BTreeSet<String> = worktree_state
        .all_dirty_paths()
        .into_iter()
        .map(|path| to_slash_path(&path))
        .filter(|path| !is_excluded(Path::new(path)))
        .collect();
    let manifest_generation = compute_manifest_generation(project_root)?;

    if index_snapshot.has_conflicts() {
        let conflicts = index_snapshot
            .conflicted_paths
            .iter()
            .map(|path| CommitScopeConflict {
                relative_path: to_slash_path(path),
                reason: "Unresolved Git index conflict.".to_owned(),
                requires_explicit_expansion: false,
            })
            .collect::<Vec<_>>();
        let unselected_preserved_count = u64::try_from(dirty_paths.len()).unwrap_or(u64::MAX);
        let approval_binding = build_approval_binding(ApprovalBindingInput {
            project_id,
            branch: current_branch.clone(),
            head_revision: head_revision.as_ref(),
            index_fingerprint: &index_snapshot.fingerprint,
            manifest_generation,
            files: &[],
            expansion_reasons: &[],
            conflicts: &conflicts,
            live_revisions: BTreeMap::new(),
            live_root_layer_digest: None,
            file_hashes: BTreeMap::new(),
        });
        return Ok(ResolvedCommitScope {
            preview: CommitScopePreview {
                protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
                selected_nodes: selected_nodes.to_vec(),
                files: Vec::new(),
                unsaved_live_scopes: Vec::new(),
                expansion_reasons: Vec::new(),
                conflicts,
                unselected_preserved_count,
                approval_binding,
                can_publish: false,
                blocked_reason: Some(CONFLICTED_INDEX_BLOCKED_REASON.to_owned()),
            },
            resolved_scenes: BTreeSet::new(),
            resolved_models: BTreeSet::new(),
            is_full_project_selection: false,
            active_live_scene: None,
            head_revision,
            current_branch,
            index_fingerprint: index_snapshot.fingerprint,
            has_conflicted_index: true,
        });
    }

    let layout = ProjectStorageLayout::new(project_root);
    let scene_members_map = collect_scene_members_best_effort(project_root, manifest);
    let model_referencers = build_model_referencers(&scene_members_map);

    let mut is_full_project_selection = false;
    let mut directly_selected_scenes = BTreeSet::new();
    let mut directly_selected_models = BTreeSet::new();
    let mut partial_member_scenes = BTreeMap::<SceneId, BTreeSet<SceneMemberId>>::new();
    let mut resolved_scenes = BTreeSet::new();
    let mut resolved_models = BTreeSet::new();
    let mut expanded_scenes = BTreeSet::new();
    let mut expanded_models = BTreeSet::new();

    for selection in selected_nodes {
        match selection {
            CommitScopeNodeSelection::Project {
                project_id: selected_project_id,
            } => {
                if *selected_project_id != project_id {
                    return Err(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::InvalidSelection,
                    });
                }
                is_full_project_selection = true;
                for scene in manifest.scenes() {
                    directly_selected_scenes.insert(scene.id);
                    resolved_scenes.insert(scene.id);
                }
                for model in manifest.models() {
                    directly_selected_models.insert(model.id);
                    resolved_models.insert(model.id);
                }
            }
            CommitScopeNodeSelection::Scene { scene_id } => {
                if manifest.scene(*scene_id).is_none() {
                    return Err(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::SceneNotFound,
                    });
                }
                directly_selected_scenes.insert(*scene_id);
                resolved_scenes.insert(*scene_id);
                let (closure_scenes, closure_models) = resolve_scene_closure_best_effort(
                    project_root,
                    manifest,
                    &scene_members_map,
                    *scene_id,
                );
                for other_scene in closure_scenes {
                    resolved_scenes.insert(other_scene);
                    if other_scene != *scene_id {
                        expanded_scenes.insert(other_scene);
                    }
                }
                for model_id in closure_models {
                    resolved_models.insert(model_id);
                    expanded_models.insert(model_id);
                }
            }
            CommitScopeNodeSelection::Model { model_id } => {
                if manifest.model(*model_id).is_none() {
                    return Err(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::InvalidSelection,
                    });
                }
                directly_selected_models.insert(*model_id);
                resolved_models.insert(*model_id);
            }
            CommitScopeNodeSelection::SceneMember {
                scene_id,
                placement_id,
            } => {
                if manifest.scene(*scene_id).is_none() {
                    return Err(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::SceneNotFound,
                    });
                }
                let member = scene_members_map
                    .get(scene_id)
                    .and_then(|members| members.iter().find(|entry| entry.id == *placement_id))
                    .ok_or(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::ScenePlacementNotFound,
                    })?;
                partial_member_scenes
                    .entry(*scene_id)
                    .or_default()
                    .insert(*placement_id);
                resolved_scenes.insert(*scene_id);
                expanded_scenes.insert(*scene_id);

                if let Ok(ancestors) =
                    crate::project::scene::timeline::affected_ancestors_child_first(
                        &scene_members_map,
                        &[*scene_id],
                    )
                {
                    for ancestor in ancestors {
                        resolved_scenes.insert(ancestor);
                        expanded_scenes.insert(ancestor);
                    }
                }

                match member.target {
                    SceneMemberTarget::Scene(child_scene_id) => {
                        if manifest.scene(child_scene_id).is_some() {
                            directly_selected_scenes.insert(child_scene_id);
                            resolved_scenes.insert(child_scene_id);
                            let (desc_scenes, desc_models) = resolve_scene_descendants_best_effort(
                                manifest,
                                &scene_members_map,
                                child_scene_id,
                            );
                            for other_scene in desc_scenes {
                                resolved_scenes.insert(other_scene);
                                if other_scene != child_scene_id {
                                    expanded_scenes.insert(other_scene);
                                }
                            }
                            for model_id in desc_models {
                                resolved_models.insert(model_id);
                                expanded_models.insert(model_id);
                            }
                        }
                    }
                    SceneMemberTarget::Model(model_id) => {
                        if manifest.model(model_id).is_some() {
                            directly_selected_models.insert(model_id);
                            resolved_models.insert(model_id);
                        }
                    }
                }
            }
        }
    }

    let mut candidates = BTreeMap::<String, CandidateFile>::new();
    let mut conflicts = Vec::<CommitScopeConflict>::new();
    let mut expansion_reasons = Vec::<CommitScopeExpansionReason>::new();
    let resolution_ctx = ScopeResolutionContext {
        project_root,
        manifest,
        layout: &layout,
        repository,
        head_tree: &head_tree,
        dirty_paths: &dirty_paths,
    };

    if is_full_project_selection {
        collect_full_project_candidates(&resolution_ctx, &mut candidates, &mut conflicts)?;
        if head_revision.is_none() && !candidates.is_empty() {
            push_expansion_reason(
                &mut expansion_reasons,
                CommitScopeExpansionReason::UnbornInitialTree,
            );
        }
    } else {
        // Resolve directly selected scenes and closure scenes.
        for &scene_id in &resolved_scenes {
            let Some(scene_entry) = manifest.scene(scene_id) else {
                continue;
            };
            let is_direct = directly_selected_scenes.contains(&scene_id);
            let is_partial_member_owner =
                !is_direct && partial_member_scenes.contains_key(&scene_id);
            let is_expanded = !is_direct && expanded_scenes.contains(&scene_id);

            let scene_abs = layout.readable_scene_path(manifest.raw(), scene_entry);
            let scene_rel = relative_slash_path(project_root, &scene_abs)?;
            let expansion_reason = if is_expanded || is_partial_member_owner {
                Some(CommitScopeExpansionReason::AncestorSceneClosure)
            } else {
                None
            };
            if maybe_insert_candidate(
                &resolution_ctx,
                &scene_rel,
                CommitScopeFileKind::CanonicalScene,
                is_expanded || is_partial_member_owner,
                expansion_reason,
                &mut candidates,
                &mut conflicts,
            )? && is_partial_member_owner
            {
                conflicts.push(CommitScopeConflict {
                    relative_path: scene_rel.clone(),
                    reason: PARTIAL_SCENE_CONFLICT_REASON.to_owned(),
                    requires_explicit_expansion: true,
                });
            }

            let import_dir = layout.readable_scene_import_dir(scene_id);
            collect_directory_candidates(
                &resolution_ctx,
                &import_dir,
                CommitScopeFileKind::OwnedAsset,
                is_expanded,
                expansion_reason,
                &mut candidates,
                &mut conflicts,
            )?;
        }

        // Resolve directly selected models and closure models.
        for &model_id in &resolved_models {
            let Some(model_entry) = manifest.model(model_id) else {
                continue;
            };
            let is_direct = directly_selected_models.contains(&model_id);
            let referencers = model_referencers.get(&model_id);
            let unselected_referencers = referencers
                .map(|scenes| {
                    scenes
                        .iter()
                        .filter(|scene_id| !directly_selected_scenes.contains(scene_id))
                        .count()
                })
                .unwrap_or(0);
            let total_referencers = referencers.map_or(0, BTreeSet::len);
            let is_shared_indirect = !is_direct && expanded_models.contains(&model_id);
            let is_shared_across_unselected = (is_shared_indirect && unselected_referencers > 0)
                || (is_direct && total_referencers > 1 && unselected_referencers > 0);
            let mark_shared = is_shared_indirect || is_shared_across_unselected;
            let expansion_reason =
                mark_shared.then_some(CommitScopeExpansionReason::SharedModelDependency);

            let wrapper_path = layout.canonical_model_wrapper_path(model_entry);
            let wrapper_rel = relative_slash_path(project_root, &wrapper_path)?;
            let model_dir = wrapper_path.parent().ok_or_else(commit_error)?;

            let mut model_changed_paths = Vec::new();
            for rel_path in collect_directory_relative_paths(project_root, model_dir, &head_tree)? {
                let kind = if mark_shared {
                    CommitScopeFileKind::SharedDependency
                } else if rel_path == wrapper_rel {
                    CommitScopeFileKind::CanonicalModel
                } else {
                    CommitScopeFileKind::OwnedAsset
                };
                if maybe_insert_candidate(
                    &resolution_ctx,
                    &rel_path,
                    kind,
                    mark_shared,
                    expansion_reason,
                    &mut candidates,
                    &mut conflicts,
                )? {
                    model_changed_paths.push(rel_path);
                }
            }

            let import_dir = layout.readable_model_import_dir(model_id);
            for rel_path in collect_directory_relative_paths(project_root, &import_dir, &head_tree)?
            {
                let kind = if mark_shared {
                    CommitScopeFileKind::SharedDependency
                } else {
                    CommitScopeFileKind::OwnedAsset
                };
                if maybe_insert_candidate(
                    &resolution_ctx,
                    &rel_path,
                    kind,
                    mark_shared,
                    expansion_reason,
                    &mut candidates,
                    &mut conflicts,
                )? {
                    model_changed_paths.push(rel_path);
                }
            }

            if is_shared_across_unselected {
                for rel_path in model_changed_paths {
                    conflicts.push(CommitScopeConflict {
                        relative_path: rel_path,
                        reason: SHARED_MODEL_CONFLICT_REASON.to_owned(),
                        requires_explicit_expansion: true,
                    });
                }
            }
        }

        // Include project.json only when unborn or when projecting this scope's
        // scenes/models onto HEAD's manifest actually produces a diff.
        if head_revision.is_some()
            && dirty_paths.contains(MANIFEST_RELATIVE_PATH)
            && manifest_differs_for_scope(
                repository,
                head_revision.as_ref().expect("checked is_some"),
                manifest,
                &resolved_scenes,
                &resolved_models,
            )?
        {
            maybe_insert_candidate(
                &resolution_ctx,
                MANIFEST_RELATIVE_PATH,
                CommitScopeFileKind::ProjectManifest,
                true,
                Some(CommitScopeExpansionReason::ManifestSynchronization),
                &mut candidates,
                &mut conflicts,
            )?;
        }

        // Unborn HEAD subset selection requires explicit approval of the initial
        // project tree (project.json, protected root scene, and manifest-referenced layers).
        if head_revision.is_none() {
            expand_unborn_initial_tree(
                &resolution_ctx,
                &mut resolved_scenes,
                &mut resolved_models,
                &mut candidates,
                &mut conflicts,
            )?;
            push_expansion_reason(
                &mut expansion_reasons,
                CommitScopeExpansionReason::UnbornInitialTree,
            );
        }
    }

    // Integrate active live session state if its scene belongs to this resolved scope.
    let mut unsaved_live_scopes = Vec::new();
    let mut live_revisions = BTreeMap::new();
    let mut active_live_scene = None;
    if let Some(summary) = live_summary
        && resolved_scenes.contains(&summary.scene_id)
        && let Some(scene_entry) = manifest.scene(summary.scene_id)
    {
        live_revisions.insert(summary.scene_id.to_string(), summary.live_revision.0);
        if summary.has_unsaved_edits {
            let scene_abs = layout.readable_scene_path(manifest.raw(), scene_entry);
            let scene_rel = relative_slash_path(project_root, &scene_abs)?;
            let is_direct =
                is_full_project_selection || directly_selected_scenes.contains(&summary.scene_id);
            let is_partial_member_owner =
                !is_direct && partial_member_scenes.contains_key(&summary.scene_id);
            let default_status = if head_tree.contains_key(&scene_rel) {
                CommitScopeChangeStatus::Modified
            } else {
                CommitScopeChangeStatus::Added
            };
            let entry = candidates.entry(scene_rel.clone()).or_insert_with(|| {
                let expanded = !is_direct;
                CandidateFile {
                    kind: CommitScopeFileKind::CanonicalScene,
                    status: default_status,
                    requires_auto_save: true,
                    expanded_from_selection: expanded,
                    expansion_reason: expanded
                        .then_some(CommitScopeExpansionReason::AncestorSceneClosure),
                }
            });
            entry.requires_auto_save = true;
            if is_partial_member_owner {
                entry.expanded_from_selection = true;
                entry.expansion_reason = Some(CommitScopeExpansionReason::AncestorSceneClosure);
                conflicts.push(CommitScopeConflict {
                    relative_path: scene_rel,
                    reason: PARTIAL_SCENE_CONFLICT_REASON.to_owned(),
                    requires_explicit_expansion: true,
                });
            }
            unsaved_live_scopes.push(summary.scene_id.to_string());
            push_expansion_reason(
                &mut expansion_reasons,
                CommitScopeExpansionReason::UnsavedLiveEdits,
            );
        }
        active_live_scene = Some(summary);
    }

    for candidate in candidates.values() {
        if let Some(reason) = candidate.expansion_reason {
            push_expansion_reason(&mut expansion_reasons, reason);
        }
    }

    let files: Vec<CommitScopeFileEntry> = candidates
        .into_iter()
        .map(|(relative_path, candidate)| CommitScopeFileEntry {
            relative_path,
            kind: candidate.kind,
            status: candidate.status,
            requires_auto_save: candidate.requires_auto_save,
            expanded_from_selection: candidate.expanded_from_selection,
            expansion_reason: candidate.expansion_reason,
        })
        .collect();

    let scope_path_set: BTreeSet<&str> = files
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    let unselected_preserved_count = u64::try_from(
        dirty_paths
            .iter()
            .filter(|path| !scope_path_set.contains(path.as_str()))
            .count(),
    )
    .unwrap_or(u64::MAX);

    conflicts.sort_by(|left, right| {
        left.relative_path
            .cmp(&right.relative_path)
            .then_with(|| left.reason.cmp(&right.reason))
            .then_with(|| {
                left.requires_explicit_expansion
                    .cmp(&right.requires_explicit_expansion)
            })
    });
    conflicts.dedup();

    let ordered_expansion_reasons = canonical_expansion_reasons(&expansion_reasons);
    let file_hashes = compute_file_hashes(project_root, &files)?;
    let approval_binding = build_approval_binding(ApprovalBindingInput {
        project_id,
        branch: current_branch.clone(),
        head_revision: head_revision.as_ref(),
        index_fingerprint: &index_snapshot.fingerprint,
        manifest_generation,
        files: &files,
        expansion_reasons: &ordered_expansion_reasons,
        conflicts: &conflicts,
        live_revisions,
        live_root_layer_digest: active_live_scene
            .as_ref()
            .map(|summary| summary.root_layer_digest),
        file_hashes,
    });

    let has_hard_conflict = conflicts
        .iter()
        .any(|conflict| !conflict.requires_explicit_expansion);
    let (can_publish, blocked_reason) = if has_hard_conflict {
        (false, Some(HARD_CONFLICT_BLOCKED_REASON.to_owned()))
    } else if files.is_empty() && unsaved_live_scopes.is_empty() {
        (false, Some(EMPTY_SCOPE_BLOCKED_REASON.to_owned()))
    } else {
        (true, None)
    };

    Ok(ResolvedCommitScope {
        preview: CommitScopePreview {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            selected_nodes: selected_nodes.to_vec(),
            files,
            unsaved_live_scopes,
            expansion_reasons: ordered_expansion_reasons,
            conflicts,
            unselected_preserved_count,
            approval_binding,
            can_publish,
            blocked_reason,
        },
        resolved_scenes,
        resolved_models,
        is_full_project_selection,
        active_live_scene,
        head_revision,
        current_branch,
        index_fingerprint: index_snapshot.fingerprint,
        has_conflicted_index: false,
    })
}

fn push_expansion_reason(
    reasons: &mut Vec<CommitScopeExpansionReason>,
    reason: CommitScopeExpansionReason,
) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn canonical_expansion_reasons(
    reasons: &[CommitScopeExpansionReason],
) -> Vec<CommitScopeExpansionReason> {
    const ORDER: [CommitScopeExpansionReason; 5] = [
        CommitScopeExpansionReason::SharedModelDependency,
        CommitScopeExpansionReason::AncestorSceneClosure,
        CommitScopeExpansionReason::ManifestSynchronization,
        CommitScopeExpansionReason::UnbornInitialTree,
        CommitScopeExpansionReason::UnsavedLiveEdits,
    ];
    ORDER
        .into_iter()
        .filter(|reason| reasons.contains(reason))
        .collect()
}

fn repository_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::RepositoryUnavailable,
    }
}

fn commit_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::CommitFailed,
    }
}
