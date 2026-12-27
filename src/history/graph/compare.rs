//! Authoritative revision and working-tree semantic comparison with Turso
//! caching, stale-HEAD validation, profile reconciliation, per-session commit
//! memoization, and cancellation.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use openusd::usd::Stage;
use project_protocol::{
    PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION, RevisionComparisonRequest, RevisionComparisonResponse,
    RevisionComparisonTarget, WorkingTreeState,
};
use usd_diff::TypedDiffConfig;
use usd_git::{GitRepository, Repository, RevisionId};
use usd_model::{DerivedSemanticIndex, HashDigest, SemanticComparisonResult};
use usd_project::{ProjectId, SceneId};
use usd_semantic::{
    DerivedExtractionInput, ProfileRegistry, SemanticConfig, SemanticExtractor,
    ValidatedEngineeringProfile, build_empty_derived_index, compute_derived_provenance,
};

use crate::project::service::ProjectApplicationService;
use crate::semantic::store::{
    SEMANTIC_CACHE_RELATIVE_PATH, match_stage_engineering_profile,
    resolve_project_layer_source_scopes, resolve_project_prior_profile_hash,
};

use super::cache_executor::TursoCacheExecutor;
use super::materialize::{OpenedRevisionStage, PreparedEndpoint, prepare_endpoint};
use super::{
    CommitHistoryError, WorkingTreeInspection, check_cancelled, check_protocol_version,
    inspect_working_tree, map_project_read_error,
};

type ProfileKey = (String, String, HashDigest);

struct CachedCommitEndpoint {
    matched_profile: Option<ValidatedEngineeringProfile>,
    extracted: Option<(Option<ProfileKey>, Arc<DerivedSemanticIndex>)>,
    is_empty_root: bool,
}

/// Shared runtime executor, profile registry, configuration, and per-commit
/// memoization reused across a commit-graph page or single revision comparison.
pub(super) struct ComparisonSession {
    cache_executor: Option<TursoCacheExecutor>,
    profile_registry: Option<ProfileRegistry>,
    semantic_config: SemanticConfig,
    diff_config: TypedDiffConfig,
    commit_cache: HashMap<String, CachedCommitEndpoint>,
}

/// Shared immutable request context passed across revision-comparison helpers.
pub(super) struct ComparisonContext<'a> {
    pub(super) repository: &'a Repository,
    pub(super) project_root: &'a Path,
    pub(super) project_id: ProjectId,
    pub(super) live_head_commit_id: Option<&'a str>,
    pub(super) cancelled: &'a AtomicBool,
}

impl ComparisonSession {
    pub(super) fn new() -> Self {
        let profile_registry = ProfileRegistry::load_latest_installed()
            .map_err(|error| {
                log::warn!(
                    "[commit-graph] profile registry unavailable; using generic extraction: {error}"
                );
            })
            .ok();

        Self {
            cache_executor: TursoCacheExecutor::new(),
            profile_registry,
            semantic_config: SemanticConfig::default(),
            diff_config: TypedDiffConfig::default(),
            commit_cache: HashMap::new(),
        }
    }

    fn match_stage_profile(&self, stage: &Stage) -> Option<ValidatedEngineeringProfile> {
        let registry = self.profile_registry.as_ref()?;
        match_stage_engineering_profile(stage, registry).cloned()
    }

    fn load_or_extract_derived_index(
        &mut self,
        project_root: &Path,
        opened: &OpenedRevisionStage,
        profile: Option<&ValidatedEngineeringProfile>,
    ) -> Result<DerivedSemanticIndex, CommitHistoryError> {
        let prior_profile_hash = resolve_project_prior_profile_hash(&opened.stage_root, profile);
        let mut input = DerivedExtractionInput {
            source_scope: opened.source_scope.clone(),
            source_proof_hash: opened.source_proof_hash,
            revision_id: opened.revision_id.clone(),
            is_dirty_working: opened.is_dirty_working,
            profile,
            prior_profile_hash,
            logical_root_dir: Some(opened.stage_root.clone()),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        };
        let expected_provenance = compute_derived_provenance(&input, &self.semantic_config);
        let extractor = SemanticExtractor::new(self.semantic_config.clone());
        let mut extract_local = || {
            input.layer_source_scopes =
                resolve_project_layer_source_scopes(&opened.stage, Some(&opened.stage_root));
            input.scene_member_paths = collect_scene_member_paths(&opened.stage, opened.scene_id);
            extractor.extract_derived_index(&opened.stage, &input)
        };

        let result = if let Some(executor) = self.cache_executor.as_mut() {
            let database_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
            executor.get_or_extract_derived_index(
                &database_path,
                &expected_provenance,
                extract_local,
            )
        } else {
            extract_local()
        };

        result.map_err(|error| {
            log::warn!(
                "[commit-graph] derived semantic index extraction failed for {}: {error:#}",
                opened.revision_id
            );
            CommitHistoryError::Unavailable(
                "Derived semantic index could not be extracted for this revision.".to_owned(),
            )
        })
    }

    fn compute_or_load_comparison(
        &mut self,
        project_root: &Path,
        baseline: &Arc<DerivedSemanticIndex>,
        target: &Arc<DerivedSemanticIndex>,
    ) -> Result<SemanticComparisonResult, CommitHistoryError> {
        let map_err = |detail: String| {
            log::warn!(
                "[commit-graph] derived comparison failed ({} -> {}): {detail}",
                baseline.provenance.revision_id,
                target.provenance.revision_id
            );
            CommitHistoryError::Unavailable(
                "Derived semantic comparison could not be computed for these revisions.".to_owned(),
            )
        };
        if let Some(executor) = self.cache_executor.as_mut() {
            let database_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
            executor
                .compute_or_load_comparison(&database_path, baseline, target, &self.diff_config)
                .map_err(|error| map_err(format!("{error:#}")))
        } else {
            usd_diff::compare_derived_indices(baseline, target, &self.diff_config)
                .map_err(|error| map_err(error.to_string()))
        }
    }
}

enum ResolvedSide {
    CachedCommit { commit_id: String },
    Fresh(PreparedEndpoint),
}

/// Authoritatively compares two project revisions (or a revision against the
/// live-overlaid working tree) without mutating the working tree on disk.
pub(crate) fn compare_revisions(
    service: &ProjectApplicationService,
    request: RevisionComparisonRequest,
    cancelled: &AtomicBool,
) -> Result<RevisionComparisonResponse, CommitHistoryError> {
    check_cancelled(cancelled)?;
    check_protocol_version(request.protocol_version)?;
    validate_target_project_id(request.project_id, &request.baseline)?;
    validate_target_project_id(request.project_id, &request.target)?;

    let (entry, _) = service
        .validated_project(request.project_id)
        .map_err(map_project_read_error)?;
    let project_root = entry.repository_locator().to_path_buf();
    let repository = Repository::open(&project_root).map_err(|error| {
        log::warn!(
            "[commit-graph] failed to open repository for project {}: {error}",
            request.project_id
        );
        CommitHistoryError::Unavailable("Project Git repository is unavailable.".to_owned())
    })?;
    check_cancelled(cancelled)?;

    let live_head_commit_id = repository
        .head()
        .map_err(|error| {
            log::warn!(
                "[commit-graph] failed to read HEAD for project {}: {error}",
                request.project_id
            );
            CommitHistoryError::Unavailable("Repository HEAD state is unavailable.".to_owned())
        })?
        .map(|revision| revision.id().to_string());

    validate_working_tree_head(&request.baseline, live_head_commit_id.as_deref())?;
    validate_working_tree_head(&request.target, live_head_commit_id.as_deref())?;

    if let RevisionComparisonTarget::Commit { commit_id } = &request.baseline {
        repository
            .read_commit(&RevisionId::new(commit_id.clone()))
            .map_err(|error| {
                log::warn!("[commit-graph] baseline commit {commit_id} missing: {error}");
                CommitHistoryError::Unavailable(
                    "Baseline commit was not found in the repository.".to_owned(),
                )
            })?;
    }

    let available_baselines =
        resolve_available_baselines(&repository, &request.target, live_head_commit_id.as_deref())?;

    let uses_working_tree =
        matches!(
            request.baseline,
            RevisionComparisonTarget::WorkingTree { .. }
        ) || matches!(request.target, RevisionComparisonTarget::WorkingTree { .. });
    let working_tree = if uses_working_tree {
        let inspection =
            inspect_working_tree(service, &repository, &project_root, request.project_id)?;
        if inspection.live_state_unavailable {
            return Err(CommitHistoryError::Unavailable(
                "Live authoring state is currently unavailable.".to_owned(),
            ));
        }
        if inspection.persistence.state == WorkingTreeState::Conflicted {
            return Err(CommitHistoryError::Unavailable(
                "Repository index contains unresolved merge conflicts.".to_owned(),
            ));
        }
        Some(inspection)
    } else {
        None
    };

    check_cancelled(cancelled)?;
    let mut session = ComparisonSession::new();
    let context = ComparisonContext {
        repository: &repository,
        project_root: &project_root,
        project_id: request.project_id,
        live_head_commit_id: live_head_commit_id.as_deref(),
        cancelled,
    };
    let result = compare_endpoints_in_session(
        &mut session,
        &context,
        &request.baseline,
        &request.target,
        working_tree.as_ref(),
    )?;

    check_cancelled(cancelled)?;
    let comparison_id = result.identity.to_canonical_key();
    Ok(RevisionComparisonResponse {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id: request.project_id,
        query_generation: request.query_generation,
        comparison_id,
        baseline: request.baseline,
        target: request.target,
        available_baselines,
        working_tree_persistence: working_tree.map(|inspection| inspection.persistence),
        result,
    })
}

/// Shared internal comparison pipeline reused by both `compare_revisions` and
/// `commit_graph` per-row summaries.
pub(super) fn compare_endpoints_in_session(
    session: &mut ComparisonSession,
    ctx: &ComparisonContext<'_>,
    baseline: &RevisionComparisonTarget,
    target: &RevisionComparisonTarget,
    working_tree: Option<&WorkingTreeInspection>,
) -> Result<SemanticComparisonResult, CommitHistoryError> {
    check_cancelled(ctx.cancelled)?;

    if baseline == target {
        let side = prepare_or_lookup_side(session, ctx, baseline, working_tree)?;
        check_cancelled(ctx.cancelled)?;
        let profile = side_profile(session, &side);
        let extracted = extract_side(session, ctx, side, profile.as_ref(), working_tree)?;
        let index = match extracted {
            ExtractedSide::Index(index) => index,
            ExtractedSide::Empty {
                revision_id,
                is_dirty_working,
            } => Arc::new(build_empty_derived_index(
                revision_id,
                is_dirty_working,
                profile.as_ref(),
                &session.semantic_config,
                None,
            )),
        };
        check_cancelled(ctx.cancelled)?;
        return session.compute_or_load_comparison(ctx.project_root, &index, &index);
    }

    let baseline_side = prepare_or_lookup_side(session, ctx, baseline, working_tree)?;
    check_cancelled(ctx.cancelled)?;
    let target_side = prepare_or_lookup_side(session, ctx, target, working_tree)?;
    check_cancelled(ctx.cancelled)?;

    let common_profile = reconcile_profiles(
        side_profile(session, &baseline_side),
        side_profile(session, &target_side),
    )?;

    let extracted_baseline = extract_side(
        session,
        ctx,
        baseline_side,
        common_profile.as_ref(),
        working_tree,
    )?;
    check_cancelled(ctx.cancelled)?;
    let extracted_target = extract_side(
        session,
        ctx,
        target_side,
        common_profile.as_ref(),
        working_tree,
    )?;
    check_cancelled(ctx.cancelled)?;

    let (baseline_index, target_index) = match (extracted_baseline, extracted_target) {
        (ExtractedSide::Index(left), ExtractedSide::Index(right)) => (left, right),
        (
            ExtractedSide::Empty {
                revision_id,
                is_dirty_working,
            },
            ExtractedSide::Index(right),
        ) => {
            let left = Arc::new(build_empty_derived_index(
                revision_id,
                is_dirty_working,
                common_profile.as_ref(),
                &session.semantic_config,
                Some(&right.stage_units),
            ));
            (left, right)
        }
        (
            ExtractedSide::Index(left),
            ExtractedSide::Empty {
                revision_id,
                is_dirty_working,
            },
        ) => {
            let right = Arc::new(build_empty_derived_index(
                revision_id,
                is_dirty_working,
                common_profile.as_ref(),
                &session.semantic_config,
                Some(&left.stage_units),
            ));
            (left, right)
        }
        (
            ExtractedSide::Empty {
                revision_id: left_rev,
                is_dirty_working: left_dirty,
            },
            ExtractedSide::Empty {
                revision_id: right_rev,
                is_dirty_working: right_dirty,
            },
        ) => {
            let left = Arc::new(build_empty_derived_index(
                left_rev,
                left_dirty,
                common_profile.as_ref(),
                &session.semantic_config,
                None,
            ));
            let right = Arc::new(build_empty_derived_index(
                right_rev,
                right_dirty,
                common_profile.as_ref(),
                &session.semantic_config,
                Some(&left.stage_units),
            ));
            (left, right)
        }
    };

    check_cancelled(ctx.cancelled)?;
    session.compute_or_load_comparison(ctx.project_root, &baseline_index, &target_index)
}

enum ExtractedSide {
    Index(Arc<DerivedSemanticIndex>),
    Empty {
        revision_id: String,
        is_dirty_working: bool,
    },
}

fn prepare_or_lookup_side(
    session: &ComparisonSession,
    ctx: &ComparisonContext<'_>,
    endpoint: &RevisionComparisonTarget,
    working_tree: Option<&WorkingTreeInspection>,
) -> Result<ResolvedSide, CommitHistoryError> {
    if let RevisionComparisonTarget::Commit { commit_id } = endpoint
        && session.commit_cache.contains_key(commit_id)
    {
        return Ok(ResolvedSide::CachedCommit {
            commit_id: commit_id.clone(),
        });
    }
    let prepared = prepare_endpoint(
        ctx.repository,
        ctx.project_root,
        ctx.project_id,
        endpoint,
        ctx.live_head_commit_id,
        working_tree,
        ctx.cancelled,
    )?;
    Ok(ResolvedSide::Fresh(prepared))
}

fn side_profile(
    session: &ComparisonSession,
    side: &ResolvedSide,
) -> Option<ValidatedEngineeringProfile> {
    match side {
        ResolvedSide::CachedCommit { commit_id } => session
            .commit_cache
            .get(commit_id)
            .and_then(|cached| cached.matched_profile.clone()),
        ResolvedSide::Fresh(PreparedEndpoint::Stage(opened)) => {
            session.match_stage_profile(&opened.stage)
        }
        ResolvedSide::Fresh(PreparedEndpoint::Empty { .. }) => None,
    }
}

fn extract_side(
    session: &mut ComparisonSession,
    ctx: &ComparisonContext<'_>,
    side: ResolvedSide,
    common_profile: Option<&ValidatedEngineeringProfile>,
    working_tree: Option<&WorkingTreeInspection>,
) -> Result<ExtractedSide, CommitHistoryError> {
    let target_profile_key = common_profile.map(profile_key);
    match side {
        ResolvedSide::CachedCommit { commit_id } => {
            if let Some(cached) = session.commit_cache.get(&commit_id) {
                if cached.is_empty_root {
                    return Ok(ExtractedSide::Empty {
                        revision_id: format!("git:{commit_id}"),
                        is_dirty_working: false,
                    });
                }
                if let Some((cached_key, index)) = &cached.extracted
                    && *cached_key == target_profile_key
                {
                    return Ok(ExtractedSide::Index(Arc::clone(index)));
                }
            }
            // Rare fallback: commit matched `None` locally and now needs extraction
            // under a different opposite-side engineering profile.
            let prepared = prepare_endpoint(
                ctx.repository,
                ctx.project_root,
                ctx.project_id,
                &RevisionComparisonTarget::Commit {
                    commit_id: commit_id.clone(),
                },
                ctx.live_head_commit_id,
                working_tree,
                ctx.cancelled,
            )?;
            extract_fresh_side(session, ctx.project_root, prepared, common_profile)
        }
        ResolvedSide::Fresh(prepared) => {
            extract_fresh_side(session, ctx.project_root, prepared, common_profile)
        }
    }
}

fn extract_fresh_side(
    session: &mut ComparisonSession,
    project_root: &Path,
    prepared: PreparedEndpoint,
    common_profile: Option<&ValidatedEngineeringProfile>,
) -> Result<ExtractedSide, CommitHistoryError> {
    match prepared {
        PreparedEndpoint::Stage(opened) => {
            let matched_profile = session.match_stage_profile(&opened.stage);
            let index = Arc::new(session.load_or_extract_derived_index(
                project_root,
                &opened,
                common_profile,
            )?);
            if !opened.is_dirty_working
                && let Some(commit_id) = opened.revision_id.strip_prefix("git:")
            {
                session.commit_cache.insert(
                    commit_id.to_owned(),
                    CachedCommitEndpoint {
                        matched_profile,
                        extracted: Some((common_profile.map(profile_key), Arc::clone(&index))),
                        is_empty_root: false,
                    },
                );
            }
            Ok(ExtractedSide::Index(index))
        }
        PreparedEndpoint::Empty {
            revision_id,
            is_dirty_working,
        } => {
            if !is_dirty_working && let Some(commit_id) = revision_id.strip_prefix("git:") {
                session.commit_cache.insert(
                    commit_id.to_owned(),
                    CachedCommitEndpoint {
                        matched_profile: None,
                        extracted: None,
                        is_empty_root: true,
                    },
                );
            }
            Ok(ExtractedSide::Empty {
                revision_id,
                is_dirty_working,
            })
        }
    }
}

fn reconcile_profiles(
    baseline: Option<ValidatedEngineeringProfile>,
    target: Option<ValidatedEngineeringProfile>,
) -> Result<Option<ValidatedEngineeringProfile>, CommitHistoryError> {
    match (baseline, target) {
        (Some(left), Some(right)) => {
            if profile_key(&left) != profile_key(&right) {
                return Err(CommitHistoryError::Unavailable(
                    "Baseline and target use incompatible engineering profiles.".to_owned(),
                ));
            }
            Ok(Some(left))
        }
        (Some(profile), None) | (None, Some(profile)) => Ok(Some(profile)),
        (None, None) => Ok(None),
    }
}

fn profile_key(profile: &ValidatedEngineeringProfile) -> ProfileKey {
    (
        profile.profile().profile_id.clone(),
        profile.profile().profile_version.clone(),
        profile.profile_hash(),
    )
}

fn validate_target_project_id(
    expected: ProjectId,
    target: &RevisionComparisonTarget,
) -> Result<(), CommitHistoryError> {
    if let RevisionComparisonTarget::WorkingTree { project_id, .. } = target
        && *project_id != expected
    {
        return Err(CommitHistoryError::InvalidRequest(
            "Working tree comparison target does not match the requested project.".to_owned(),
        ));
    }
    Ok(())
}

fn validate_working_tree_head(
    target: &RevisionComparisonTarget,
    live_head_commit_id: Option<&str>,
) -> Result<(), CommitHistoryError> {
    if let RevisionComparisonTarget::WorkingTree { head_commit_id, .. } = target
        && head_commit_id.as_deref() != live_head_commit_id
    {
        return Err(CommitHistoryError::Unavailable(
            "Working tree HEAD changed; refresh commit graph before comparing.".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_available_baselines(
    repository: &Repository,
    target: &RevisionComparisonTarget,
    live_head_commit_id: Option<&str>,
) -> Result<Vec<RevisionComparisonTarget>, CommitHistoryError> {
    match target {
        RevisionComparisonTarget::Commit { commit_id } => {
            let commit = repository
                .read_commit(&RevisionId::new(commit_id.clone()))
                .map_err(|error| {
                    log::warn!("[commit-graph] target commit {commit_id} missing: {error}");
                    CommitHistoryError::Unavailable(
                        "Target commit was not found in the repository.".to_owned(),
                    )
                })?;
            if commit.parents.is_empty() {
                Ok(vec![RevisionComparisonTarget::Empty])
            } else {
                Ok(commit
                    .parents
                    .into_iter()
                    .map(|parent| RevisionComparisonTarget::Commit {
                        commit_id: parent.to_string(),
                    })
                    .collect())
            }
        }
        RevisionComparisonTarget::WorkingTree { .. } => Ok(vec![match live_head_commit_id {
            Some(head) => RevisionComparisonTarget::Commit {
                commit_id: head.to_owned(),
            },
            None => RevisionComparisonTarget::Empty,
        }]),
        RevisionComparisonTarget::Empty => Ok(vec![RevisionComparisonTarget::Empty]),
    }
}

fn collect_scene_member_paths(stage: &Stage, scene_id: Option<SceneId>) -> Vec<(String, String)> {
    let Some(scene_id) = scene_id else {
        return Vec::new();
    };
    let Ok(members) =
        crate::project::scene::authoring::read_scene_members_from_stage(stage, scene_id)
    else {
        return Vec::new();
    };
    members
        .into_iter()
        .filter_map(|member| {
            crate::project::scene::authoring::scene_member_path_for_stage(stage, member.id)
                .ok()
                .map(|path| (member.id.to_string(), path))
        })
        .collect()
}
