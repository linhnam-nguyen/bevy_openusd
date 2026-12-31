//! Paginated commit-graph DAG query and synthetic working-tree row summary.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use project_protocol::{
    CommitGraphEntry, CommitGraphPagination, CommitGraphParentRef, CommitGraphRef,
    CommitGraphRefKind, CommitGraphRequest, CommitGraphResponse, ComparisonAvailability,
    DEFAULT_COMMIT_GRAPH_PAGE_SIZE, MAX_COMMIT_GRAPH_PAGE_SIZE,
    PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION, RevisionComparisonTarget, WorkingTreeRowSummary,
    WorkingTreeState,
};
use usd_git::{BranchInfo, GitRepository, Repository, RevisionId, TagInfo};

use crate::project::service::ProjectApplicationService;

use super::compare::{ComparisonContext, ComparisonSession, compare_endpoints_in_session};
use super::{
    CommitHistoryError, WorkingTreeInspection, check_cancelled, check_protocol_version,
    inspect_working_tree, map_project_read_error,
};

/// Maximum total authored USD bytes under an uncommitted (unborn-HEAD) project
/// for which `commit_graph` computes an eager `Empty -> WorkingTree` summary.
const MAX_EAGER_UNBORN_WORKING_TREE_USD_BYTES: u64 = 16 * 1024 * 1024;
const LARGE_UNBORN_PROJECT_COMPARISON_REASON: &str = "Initial commit required before summarizing large uncommitted projects; open a comparison on demand.";

/// Returns one paginated slice of a project's commit DAG plus the page-1
/// synthetic working-tree summary.
pub(crate) fn commit_graph(
    service: &ProjectApplicationService,
    request: CommitGraphRequest,
    cancelled: &AtomicBool,
) -> Result<CommitGraphResponse, CommitHistoryError> {
    check_cancelled(cancelled)?;
    check_protocol_version(request.protocol_version)?;

    let page_size = normalize_page_size(request.page_size);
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

    let head_commit_id = repository
        .head()
        .map_err(|error| {
            log::warn!(
                "[commit-graph] failed to read HEAD for project {}: {error}",
                request.project_id
            );
            CommitHistoryError::Unavailable("Repository HEAD state is unavailable.".to_owned())
        })?
        .map(|revision| revision.id().to_string());
    let current_branch = repository.current_branch().map_err(|error| {
        log::warn!(
            "[commit-graph] failed to read current branch for project {}: {error}",
            request.project_id
        );
        CommitHistoryError::Unavailable("Repository branch state is unavailable.".to_owned())
    })?;
    let branches = repository.branches().map_err(|error| {
        log::warn!(
            "[commit-graph] failed to read local branches for project {}: {error}",
            request.project_id
        );
        CommitHistoryError::Unavailable("Repository branches are unavailable.".to_owned())
    })?;
    let tags = repository.tags().map_err(|error| {
        log::warn!(
            "[commit-graph] failed to read tags for project {}: {error}",
            request.project_id
        );
        CommitHistoryError::Unavailable("Repository tags are unavailable.".to_owned())
    })?;

    let tips = resolve_starting_tips(
        request.branch.as_deref(),
        &branches,
        head_commit_id.as_deref(),
        current_branch.as_deref(),
    )?;

    let dag_page = repository
        .dag_history_page(&tips, request.cursor.as_deref(), page_size as usize)
        .map_err(|error| match error {
            usd_git::Error::InvalidRevisionSpec(_) => CommitHistoryError::InvalidRequest(
                "Invalid commit graph pagination cursor.".to_owned(),
            ),
            other => {
                log::warn!(
                    "[commit-graph] DAG pagination failed for project {}: {other}",
                    request.project_id
                );
                CommitHistoryError::Unavailable(
                    "Commit history could not be read from the repository.".to_owned(),
                )
            }
        })?;
    check_cancelled(cancelled)?;

    let branches_by_commit = index_branches_by_commit(&branches);
    let tags_by_commit = index_tags_by_commit(&tags);
    let loaded_ids: HashSet<&str> = dag_page
        .commits
        .iter()
        .map(|commit| commit.id.as_str())
        .collect();
    let mut unloaded_parents = BTreeSet::new();

    let mut session = ComparisonSession::new();
    let comparison_ctx = ComparisonContext {
        repository: &repository,
        project_root: &project_root,
        project_id: request.project_id,
        live_head_commit_id: head_commit_id.as_deref(),
        cancelled,
    };
    let mut entries = Vec::with_capacity(dag_page.commits.len());

    for commit in &dag_page.commits {
        check_cancelled(cancelled)?;
        let commit_id = commit.id.to_string();
        let short_hash: String = commit_id.chars().take(7).collect();
        let message = commit
            .message
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let chronology_epoch_secs = commit.committer.time_seconds;
        let timestamp_label = format_utc_timestamp(chronology_epoch_secs);
        let refs = collect_commit_refs(
            &commit_id,
            head_commit_id.as_deref(),
            &branches_by_commit,
            &tags_by_commit,
        );

        let mut parents = Vec::with_capacity(commit.parents.len());
        for parent in &commit.parents {
            let parent_id = parent.to_string();
            let loaded_in_page = loaded_ids.contains(parent_id.as_str());
            if !loaded_in_page {
                unloaded_parents.insert(parent_id.clone());
            }
            parents.push(CommitGraphParentRef {
                commit_id: parent_id,
                loaded_in_page,
            });
        }

        let default_baseline_commit_id = commit.parents.first().map(ToString::to_string);
        let baseline_target = match &default_baseline_commit_id {
            Some(parent_id) => RevisionComparisonTarget::Commit {
                commit_id: parent_id.clone(),
            },
            None => RevisionComparisonTarget::Empty,
        };
        let target = RevisionComparisonTarget::Commit {
            commit_id: commit_id.clone(),
        };

        let (comparison_summary, comparison_availability) = match compare_endpoints_in_session(
            &mut session,
            &comparison_ctx,
            &baseline_target,
            &target,
            None,
        ) {
            Ok(result) => (Some(result.summary), ComparisonAvailability::Ready),
            Err(CommitHistoryError::Cancelled) => return Err(CommitHistoryError::Cancelled),
            Err(CommitHistoryError::Unavailable(reason)) => {
                (None, ComparisonAvailability::Unavailable { reason })
            }
            Err(other) => (
                None,
                ComparisonAvailability::Failed {
                    reason: other.to_string(),
                },
            ),
        };

        entries.push(CommitGraphEntry {
            commit_id,
            short_hash,
            message,
            author: commit.author.name.clone(),
            timestamp_label,
            chronology_epoch_secs,
            refs,
            parents,
            default_baseline_commit_id,
            comparison_summary,
            comparison_availability,
        });
    }

    let working_tree = if request.cursor.is_none() {
        check_cancelled(cancelled)?;
        let inspection =
            inspect_working_tree(service, &repository, &project_root, request.project_id)?;
        Some(build_working_tree_row(
            &mut session,
            &comparison_ctx,
            current_branch,
            &inspection,
        )?)
    } else {
        None
    };

    check_cancelled(cancelled)?;
    Ok(CommitGraphResponse {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id: request.project_id,
        branch: request.branch,
        query_generation: request.query_generation,
        head_commit_id,
        working_tree,
        entries,
        pagination: CommitGraphPagination {
            next_cursor: dag_page.next_cursor,
            has_more: dag_page.has_more,
            total_loaded: dag_page.total_loaded as u64,
            unloaded_parent_ids: unloaded_parents.into_iter().collect(),
        },
    })
}

fn build_working_tree_row(
    session: &mut ComparisonSession,
    ctx: &ComparisonContext<'_>,
    current_branch: Option<String>,
    inspection: &WorkingTreeInspection,
) -> Result<WorkingTreeRowSummary, CommitHistoryError> {
    let head_commit_id = ctx.live_head_commit_id;
    let project_id = ctx.project_id;
    let (comparison_summary, comparison_availability) =
        if inspection.persistence.state == WorkingTreeState::Conflicted {
            (
                None,
                ComparisonAvailability::Unavailable {
                    reason: "Repository index contains unresolved merge conflicts.".to_owned(),
                },
            )
        } else if inspection.live_state_unavailable {
            (
                None,
                ComparisonAvailability::Unavailable {
                    reason: "Live authoring state is currently unavailable.".to_owned(),
                },
            )
        } else if head_commit_id.is_none()
            && authored_usd_bytes_exceeds_limit(
                ctx.project_root,
                MAX_EAGER_UNBORN_WORKING_TREE_USD_BYTES,
                ctx.cancelled,
            )?
        {
            (
                None,
                ComparisonAvailability::Unavailable {
                    reason: LARGE_UNBORN_PROJECT_COMPARISON_REASON.to_owned(),
                },
            )
        } else {
            let baseline = match head_commit_id {
                Some(head) => RevisionComparisonTarget::Commit {
                    commit_id: head.to_owned(),
                },
                None => RevisionComparisonTarget::Empty,
            };
            let target = RevisionComparisonTarget::WorkingTree {
                project_id,
                head_commit_id: head_commit_id.map(str::to_owned),
            };
            match compare_endpoints_in_session(session, ctx, &baseline, &target, Some(inspection)) {
                Ok(result) => (Some(result.summary), ComparisonAvailability::Ready),
                Err(CommitHistoryError::Cancelled) => return Err(CommitHistoryError::Cancelled),
                Err(CommitHistoryError::Unavailable(reason)) => {
                    (None, ComparisonAvailability::Unavailable { reason })
                }
                Err(other) => (
                    None,
                    ComparisonAvailability::Failed {
                        reason: other.to_string(),
                    },
                ),
            }
        };

    Ok(WorkingTreeRowSummary {
        project_id,
        branch: current_branch,
        head_commit_id: head_commit_id.map(str::to_owned),
        state: inspection.persistence.state,
        has_unsaved_edits: inspection.persistence.has_unsaved_edits,
        staged_path_count: inspection.persistence.staged_path_count,
        unstaged_path_count: inspection.persistence.unstaged_path_count,
        untracked_path_count: inspection.persistence.untracked_path_count,
        comparison_summary,
        comparison_availability,
    })
}

fn authored_usd_bytes_exceeds_limit(
    project_root: &Path,
    max_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<bool, CommitHistoryError> {
    let mut pending_dirs = vec![project_root.to_path_buf()];
    let mut total_bytes = 0_u64;

    while let Some(dir) = pending_dirs.pop() {
        check_cancelled(cancelled)?;
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let name = entry.file_name();
                if name == ".git" || name == ".usdhub" {
                    continue;
                }
                pending_dirs.push(entry.path());
                continue;
            }
            if file_type.is_file() {
                let path = entry.path();
                if !is_authored_usd_path(&path) {
                    continue;
                }
                if let Ok(metadata) = entry.metadata() {
                    total_bytes = total_bytes.saturating_add(metadata.len());
                    if total_bytes > max_bytes {
                        return Ok(true);
                    }
                }
            }
        }
    }

    Ok(false)
}

fn is_authored_usd_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("usd")
                || ext.eq_ignore_ascii_case("usda")
                || ext.eq_ignore_ascii_case("usdc")
                || ext.eq_ignore_ascii_case("usdz")
        })
}

fn normalize_page_size(requested: u32) -> u32 {
    if requested == 0 {
        DEFAULT_COMMIT_GRAPH_PAGE_SIZE
    } else {
        requested.min(MAX_COMMIT_GRAPH_PAGE_SIZE)
    }
}

fn resolve_starting_tips(
    requested_branch: Option<&str>,
    branches: &[BranchInfo],
    head_commit_id: Option<&str>,
    current_branch: Option<&str>,
) -> Result<Vec<RevisionId>, CommitHistoryError> {
    if let Some(branch_name) = requested_branch {
        if let Some(branch) = branches.iter().find(|branch| branch.name == branch_name) {
            return Ok(vec![branch.tip.clone()]);
        }
        if head_commit_id.is_none() && current_branch == Some(branch_name) {
            return Ok(Vec::new());
        }
        return Err(CommitHistoryError::Unavailable(format!(
            "Branch '{branch_name}' does not exist."
        )));
    }

    let mut tips: Vec<RevisionId> = branches.iter().map(|branch| branch.tip.clone()).collect();
    if let Some(head) = head_commit_id {
        tips.push(RevisionId::new(head.to_owned()));
    }
    Ok(tips)
}

fn index_branches_by_commit<'a>(branches: &'a [BranchInfo]) -> BTreeMap<&'a str, Vec<&'a str>> {
    let mut map: BTreeMap<&'a str, Vec<&'a str>> = BTreeMap::new();
    for branch in branches {
        map.entry(branch.tip.as_str())
            .or_default()
            .push(branch.name.as_str());
    }
    for names in map.values_mut() {
        names.sort_unstable();
        names.dedup();
    }
    map
}

fn index_tags_by_commit<'a>(tags: &'a [TagInfo]) -> BTreeMap<&'a str, Vec<&'a str>> {
    let mut map: BTreeMap<&'a str, Vec<&'a str>> = BTreeMap::new();
    for tag in tags {
        map.entry(tag.target.as_str())
            .or_default()
            .push(tag.name.as_str());
    }
    for names in map.values_mut() {
        names.sort_unstable();
        names.dedup();
    }
    map
}

fn collect_commit_refs(
    commit_id: &str,
    head_commit_id: Option<&str>,
    branches_by_commit: &BTreeMap<&str, Vec<&str>>,
    tags_by_commit: &BTreeMap<&str, Vec<&str>>,
) -> Vec<CommitGraphRef> {
    let mut refs = Vec::new();
    if head_commit_id == Some(commit_id) {
        refs.push(CommitGraphRef {
            kind: CommitGraphRefKind::Head,
            name: "HEAD".to_owned(),
        });
    }
    if let Some(branch_names) = branches_by_commit.get(commit_id) {
        for &name in branch_names {
            refs.push(CommitGraphRef {
                kind: CommitGraphRefKind::Branch,
                name: name.to_owned(),
            });
        }
    }
    if let Some(tag_names) = tags_by_commit.get(commit_id) {
        for &name in tag_names {
            refs.push(CommitGraphRef {
                kind: CommitGraphRefKind::Tag,
                name: name.to_owned(),
            });
        }
    }
    refs
}

fn format_utc_timestamp(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`
/// using Howard Hinnant's integer civil-date algorithm.
fn civil_from_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    (year, month as u32, day as u32)
}
