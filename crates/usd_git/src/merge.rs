use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use gix::bstr::ByteSlice;
use gix::diff::tree_with_rewrites::Change;
use gix::merge::blob::builtin_driver::text::Labels;
use gix::merge::tree::Conflict;
use gix::merge::tree::ResolutionFailure;
use gix::merge::tree::TreatAsUnresolved;
use gix::object::tree::EntryKind;

use crate::BranchName;
use crate::Error;
use crate::GitRepository;
use crate::Repository;
use crate::Result;
use crate::RevisionId;
use crate::branch;
use crate::commit;
use crate::index;
use crate::repository;

/// Classification of an unresolved 3-way branch merge conflict.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum MergeConflictKind {
    Content,
    DeleteModify,
    AddAdd,
    ModeOrType,
}

/// Explicit per-path conflict resolution choice during branch merge materialization.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum MergeConflictChoice {
    KeepOurs,
    AcceptTheirs,
}

/// Details for one unresolved path conflict discovered during 3-way branch merge planning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchMergeConflict {
    pub path: PathBuf,
    pub kind: MergeConflictKind,
    pub base_blob: Option<Vec<u8>>,
    pub ours_blob: Option<Vec<u8>>,
    pub theirs_blob: Option<Vec<u8>>,
}

/// Read-only plan describing a local branch merge into the current branch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchMergePlan {
    pub target_branch: String,
    pub source_branch: String,
    pub target_head: RevisionId,
    pub source_head: RevisionId,
    pub merge_base: Option<RevisionId>,
    pub index_fingerprint: String,
    pub up_to_date: bool,
    pub fast_forward: bool,
    pub conflicts: Vec<BranchMergeConflict>,
    pub changed_paths: Vec<PathBuf>,
}

/// Outcome of single-pass local branch merge planning and optional candidate materialization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchMergeCandidate {
    /// Target branch already contains the source branch; nothing was materialized.
    UpToDate(BranchMergePlan),
    /// Candidate tree was materialized cleanly into the destination directory.
    Materialized(BranchMergePlan),
    /// Unresolved conflicts prevent materialization; `destination` was left untouched.
    UnresolvedConflicts(BranchMergePlan),
}

/// Input to publish a planned local branch merge into the current branch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishBranchMergeRequest {
    pub source_branch: BranchName,
    pub expected_target_branch: String,
    pub expected_target_head: RevisionId,
    pub expected_source_head: RevisionId,
    pub expected_index_fingerprint: String,
    pub validated_source_directory: Option<PathBuf>,
    pub message: String,
}

/// Result of publishing a local branch merge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishBranchMergeResult {
    pub revision: RevisionId,
    pub fast_forward: bool,
    pub up_to_date: bool,
    pub changed_paths: Vec<PathBuf>,
}

struct PreparedMergeContext {
    target_branch: String,
    target_head: RevisionId,
    source_head: RevisionId,
    ours_oid: gix::ObjectId,
    theirs_oid: gix::ObjectId,
    merge_base_oid: gix::ObjectId,
    index_fingerprint: String,
}

pub(crate) fn prepare_branch_merge_candidate(
    repository: &Repository,
    source_branch: &BranchName,
    resolutions: Option<&BTreeMap<PathBuf, MergeConflictChoice>>,
    destination: &Path,
) -> Result<BranchMergeCandidate> {
    let prepared = prepare_merge_context(repository, source_branch)?;
    let merge_base_id = RevisionId::new(prepared.merge_base_oid.to_string());

    if prepared.merge_base_oid == prepared.theirs_oid {
        return Ok(BranchMergeCandidate::UpToDate(BranchMergePlan {
            target_branch: prepared.target_branch,
            source_branch: source_branch.as_str().to_owned(),
            target_head: prepared.target_head,
            source_head: prepared.source_head,
            merge_base: Some(merge_base_id),
            index_fingerprint: prepared.index_fingerprint,
            up_to_date: true,
            fast_forward: false,
            conflicts: Vec::new(),
            changed_paths: Vec::new(),
        }));
    }

    if prepared.merge_base_oid == prepared.ours_oid {
        repository::ensure_destination_is_empty(destination)?;
        let changed_paths = branch::changed_paths_between(
            repository,
            &prepared.target_head,
            &prepared.source_head,
        )?;
        fs::create_dir_all(destination)?;
        let commit = repository.commit_for_id(&prepared.source_head)?;
        let tree = commit.tree().map_err(Error::git)?;
        let mut file_count = 0usize;
        repository::materialize_tree(&tree, destination, Path::new(""), &mut file_count)?;
        return Ok(BranchMergeCandidate::Materialized(BranchMergePlan {
            target_branch: prepared.target_branch,
            source_branch: source_branch.as_str().to_owned(),
            target_head: prepared.target_head,
            source_head: prepared.source_head,
            merge_base: Some(merge_base_id),
            index_fingerprint: prepared.index_fingerprint,
            up_to_date: false,
            fast_forward: true,
            conflicts: Vec::new(),
            changed_paths,
        }));
    }

    let normalized_resolutions = match resolutions {
        Some(map) => {
            let mut normalized = BTreeMap::new();
            for (path, choice) in map {
                normalized.insert(index::normalize_relative_path(path)?, *choice);
            }
            Some(normalized)
        }
        None => None,
    };

    let mem_repo = repository.inner.clone().with_object_memory();
    let mut outcome = run_in_memory_commit_merge(
        &mem_repo,
        &prepared.target_branch,
        source_branch.as_str(),
        prepared.ours_oid,
        prepared.theirs_oid,
    )?;

    let ours_tree_id = mem_repo
        .find_commit(prepared.ours_oid)
        .map_err(Error::git)?
        .tree_id()
        .map_err(Error::git)?
        .detach();
    let theirs_tree_id = mem_repo
        .find_commit(prepared.theirs_oid)
        .map_err(Error::git)?
        .tree_id()
        .map_err(Error::git)?
        .detach();

    let conflicts = collect_unresolved_conflicts(
        &mem_repo,
        outcome.merge_base_tree_id,
        ours_tree_id,
        theirs_tree_id,
        &outcome.tree_merge.conflicts,
    )?;

    if !conflicts.is_empty() {
        let mut conflict_paths = BTreeSet::new();
        for conflict in &conflicts {
            conflict_paths.insert(index::normalize_relative_path(&conflict.path)?);
        }

        let fully_and_exactly_resolved = normalized_resolutions.as_ref().is_some_and(|resolved| {
            resolved.len() == conflict_paths.len()
                && conflict_paths
                    .iter()
                    .all(|path| resolved.contains_key(path))
        });

        if !fully_and_exactly_resolved {
            let candidate_tree_id = outcome
                .tree_merge
                .tree
                .write()
                .map_err(Error::git)?
                .detach();
            let mut changed_paths = diff_tree_paths(&mem_repo, ours_tree_id, candidate_tree_id)?
                .into_iter()
                .collect::<BTreeSet<_>>();
            for conflict in &conflicts {
                changed_paths.insert(conflict.path.clone());
            }

            return Ok(BranchMergeCandidate::UnresolvedConflicts(BranchMergePlan {
                target_branch: prepared.target_branch,
                source_branch: source_branch.as_str().to_owned(),
                target_head: prepared.target_head,
                source_head: prepared.source_head,
                merge_base: Some(merge_base_id),
                index_fingerprint: prepared.index_fingerprint,
                up_to_date: false,
                fast_forward: false,
                conflicts,
                changed_paths: changed_paths.into_iter().collect(),
            }));
        }

        repository::ensure_destination_is_empty(destination)?;
        let resolved_map = normalized_resolutions
            .as_ref()
            .expect("conflict resolutions verified present above");
        let ours_tree = mem_repo.find_tree(ours_tree_id).map_err(Error::git)?;
        let theirs_tree = mem_repo.find_tree(theirs_tree_id).map_err(Error::git)?;

        for conflict in &outcome.tree_merge.conflicts {
            if !conflict.is_unresolved(TreatAsUnresolved::git()) {
                continue;
            }
            let primary_path = conflict_path(conflict)?;
            for side_path in provisional_side_paths(conflict)? {
                if side_path != primary_path {
                    outcome
                        .tree_merge
                        .tree
                        .remove(side_path.as_str())
                        .map_err(Error::git)?;
                }
            }
        }

        for conflict in &conflicts {
            let normalized = index::normalize_relative_path(&conflict.path)?;
            let choice = resolved_map
                .get(&normalized)
                .copied()
                .expect("every conflict resolution was validated above");
            let chosen_tree = match choice {
                MergeConflictChoice::KeepOurs => &ours_tree,
                MergeConflictChoice::AcceptTheirs => &theirs_tree,
            };

            outcome
                .tree_merge
                .tree
                .remove(normalized.as_str())
                .map_err(Error::git)?;

            if let Some(entry) = chosen_tree
                .lookup_entry_by_path(Path::new(&normalized))
                .map_err(Error::git)?
            {
                let kind = entry.mode().kind();
                if kind == EntryKind::Commit {
                    return Err(Error::UnsupportedEntry {
                        path: conflict.path.clone(),
                        kind: "submodule".to_owned(),
                    });
                }
                outcome
                    .tree_merge
                    .tree
                    .upsert(normalized.as_str(), kind, entry.object_id())
                    .map_err(Error::git)?;
            }
        }
    } else {
        repository::ensure_destination_is_empty(destination)?;
    }

    let final_tree_id = outcome
        .tree_merge
        .tree
        .write()
        .map_err(Error::git)?
        .detach();
    let changed_paths = diff_tree_paths(&mem_repo, ours_tree_id, final_tree_id)?;

    fs::create_dir_all(destination)?;
    let final_tree = mem_repo.find_tree(final_tree_id).map_err(Error::git)?;
    let mut file_count = 0usize;
    repository::materialize_tree(&final_tree, destination, Path::new(""), &mut file_count)?;

    Ok(BranchMergeCandidate::Materialized(BranchMergePlan {
        target_branch: prepared.target_branch,
        source_branch: source_branch.as_str().to_owned(),
        target_head: prepared.target_head,
        source_head: prepared.source_head,
        merge_base: Some(merge_base_id),
        index_fingerprint: prepared.index_fingerprint,
        up_to_date: false,
        fast_forward: false,
        conflicts,
        changed_paths,
    }))
}

pub(crate) fn publish_branch_merge(
    repository: &mut Repository,
    request: PublishBranchMergeRequest,
) -> Result<PublishBranchMergeResult> {
    let snapshot = index::index_snapshot(repository)?;
    if snapshot.has_conflicts() {
        return Err(Error::ConflictedIndex(snapshot.conflicted_paths));
    }
    if branch::working_tree_status(repository)?.dirty {
        return Err(Error::DirtyWorkingTree);
    }

    let current_branch = repository.current_branch()?;
    if current_branch.as_deref() != Some(request.expected_target_branch.as_str()) {
        return Err(Error::ConcurrentChange(format!(
            "active branch changed from {:?} to {:?}",
            Some(&request.expected_target_branch),
            current_branch
        )));
    }
    if request.expected_target_branch == request.source_branch.as_str() {
        return Err(Error::CannotMergeCurrentBranch(
            request.expected_target_branch,
        ));
    }

    let current_head = repository.head()?.map(|revision| revision.id().clone());
    if current_head.as_ref() != Some(&request.expected_target_head) {
        return Err(Error::ConcurrentChange(format!(
            "HEAD moved from {:?} to {:?}",
            Some(&request.expected_target_head),
            current_head
        )));
    }

    let source_oid = resolve_local_branch_oid(repository, &request.source_branch)?;
    let actual_source_head = RevisionId::new(source_oid.to_string());
    if actual_source_head != request.expected_source_head {
        return Err(Error::ConcurrentChange(format!(
            "source branch {:?} moved from {} to {}",
            request.source_branch.as_str(),
            request.expected_source_head,
            actual_source_head
        )));
    }

    if snapshot.fingerprint != request.expected_index_fingerprint {
        return Err(Error::ConcurrentChange(
            "Git index changed after merge plan snapshot".to_owned(),
        ));
    }

    let ours_oid = gix::ObjectId::from_hex(request.expected_target_head.as_str().as_bytes())
        .map_err(Error::git)?;
    let merge_base_oid = repository
        .inner
        .merge_base(ours_oid, source_oid)
        .map_err(Error::git)?
        .map(|id| id.detach())
        .ok_or(Error::UnrelatedHistories)?;

    if merge_base_oid == source_oid {
        return Ok(PublishBranchMergeResult {
            revision: request.expected_target_head,
            fast_forward: false,
            up_to_date: true,
            changed_paths: Vec::new(),
        });
    }

    let fast_forward = merge_base_oid == ours_oid;
    let theirs_tree_id = repository
        .inner
        .find_commit(source_oid)
        .map_err(Error::git)?
        .tree_id()
        .map_err(Error::git)?
        .detach();

    if fast_forward && request.validated_source_directory.is_none() {
        let changed_paths = branch::changed_paths_between(
            repository,
            &request.expected_target_head,
            &request.expected_source_head,
        )?;
        let revision = publish_fast_forward_ref(
            repository,
            ours_oid,
            source_oid,
            &request.expected_target_branch,
            request.source_branch.as_str(),
        )?;
        checkout_tree_into_worktree(repository, theirs_tree_id).map_err(|error| {
            Error::PostCommitIndexReconcileFailed {
                revision: revision.clone(),
                detail: error.to_string(),
            }
        })?;
        return Ok(PublishBranchMergeResult {
            revision,
            fast_forward: true,
            up_to_date: false,
            changed_paths,
        });
    }

    let source_dir = request
        .validated_source_directory
        .ok_or_else(|| Error::InvalidSourceDirectory(PathBuf::new()))?;
    if !source_dir.is_dir() {
        return Err(Error::InvalidSourceDirectory(source_dir));
    }

    let base_records = index::head_tree_records(repository)?;
    let mut candidate_records = BTreeMap::new();
    let candidate_tree_id = commit::write_source_tree(
        &repository.inner,
        &source_dir,
        "",
        commit::SourceTreeBlobMode::Commit {
            committed_scope: None,
            snapshot: &snapshot,
            base_records: &base_records,
        },
        &mut candidate_records,
    )?;

    let mut changed_paths = BTreeSet::new();
    for path in base_records.keys().chain(candidate_records.keys()) {
        if base_records.get(path) != candidate_records.get(path) {
            changed_paths.insert(PathBuf::from(path));
        }
    }
    let changed_paths = changed_paths.into_iter().collect::<Vec<_>>();

    if fast_forward && candidate_tree_id == theirs_tree_id {
        let revision = publish_fast_forward_ref(
            repository,
            ours_oid,
            source_oid,
            &request.expected_target_branch,
            request.source_branch.as_str(),
        )?;
        checkout_tree_into_worktree(repository, theirs_tree_id).map_err(|error| {
            Error::PostCommitIndexReconcileFailed {
                revision: revision.clone(),
                detail: error.to_string(),
            }
        })?;
        return Ok(PublishBranchMergeResult {
            revision,
            fast_forward: true,
            up_to_date: false,
            changed_paths,
        });
    }

    let message = commit::validate_and_normalize_message(request.message)?;
    let revision = commit::publish_commit_ref_with_parents(
        repository,
        &message,
        candidate_tree_id,
        &[ours_oid, source_oid],
        Some(&request.expected_target_head),
        Some(request.expected_target_branch.as_str()),
        "merge",
    )?;

    checkout_tree_into_worktree(repository, candidate_tree_id).map_err(|error| {
        Error::PostCommitIndexReconcileFailed {
            revision: revision.clone(),
            detail: error.to_string(),
        }
    })?;

    Ok(PublishBranchMergeResult {
        revision,
        fast_forward: false,
        up_to_date: false,
        changed_paths,
    })
}

fn prepare_merge_context(
    repository: &Repository,
    source_branch: &BranchName,
) -> Result<PreparedMergeContext> {
    let snapshot = index::index_snapshot(repository)?;
    if snapshot.has_conflicts() {
        return Err(Error::ConflictedIndex(snapshot.conflicted_paths));
    }
    if branch::working_tree_status(repository)?.dirty {
        return Err(Error::DirtyWorkingTree);
    }

    let Some(head_revision) = repository.head()? else {
        return Err(Error::UnbornHead);
    };
    let Some(target_branch) = repository.current_branch()? else {
        return Err(Error::DetachedHead);
    };
    if target_branch == source_branch.as_str() {
        return Err(Error::CannotMergeCurrentBranch(target_branch));
    }

    let target_head = head_revision.id().clone();
    let ours_oid = gix::ObjectId::from_hex(target_head.as_str().as_bytes()).map_err(Error::git)?;
    let theirs_oid = resolve_local_branch_oid(repository, source_branch)?;
    let source_head = RevisionId::new(theirs_oid.to_string());

    let merge_base_oid = repository
        .inner
        .merge_base(ours_oid, theirs_oid)
        .map_err(Error::git)?
        .map(|id| id.detach())
        .ok_or(Error::UnrelatedHistories)?;

    Ok(PreparedMergeContext {
        target_branch,
        target_head,
        source_head,
        ours_oid,
        theirs_oid,
        merge_base_oid,
        index_fingerprint: snapshot.fingerprint,
    })
}

fn resolve_local_branch_oid(
    repository: &Repository,
    branch_name: &BranchName,
) -> Result<gix::ObjectId> {
    let full_name = format!("refs/heads/{}", branch_name.as_str());
    let mut reference = repository
        .inner
        .try_find_reference(&full_name)
        .map_err(Error::git)?
        .ok_or_else(|| Error::BranchNotFound(branch_name.as_str().to_owned()))?;
    let commit = reference.peel_to_commit().map_err(Error::git)?;
    Ok(commit.id().detach())
}

fn run_in_memory_commit_merge<'repo>(
    mem_repo: &'repo gix::Repository,
    target_branch: &str,
    source_branch: &str,
    ours_oid: gix::ObjectId,
    theirs_oid: gix::ObjectId,
) -> Result<gix::merge::commit::Outcome<'repo>> {
    let labels = Labels {
        ancestor: Some("base".as_bytes().as_bstr()),
        current: Some(target_branch.as_bytes().as_bstr()),
        other: Some(source_branch.as_bytes().as_bstr()),
    };
    let tree_options = mem_repo
        .tree_merge_options()
        .map_err(Error::git)?
        .with_rewrites(None);
    let commit_options = gix::merge::commit::Options::from(tree_options);
    mem_repo
        .merge_commits(ours_oid, theirs_oid, labels, commit_options)
        .map_err(Error::git)
}

fn collect_unresolved_conflicts(
    mem_repo: &gix::Repository,
    base_tree_id: gix::ObjectId,
    ours_tree_id: gix::ObjectId,
    theirs_tree_id: gix::ObjectId,
    conflicts: &[Conflict],
) -> Result<Vec<BranchMergeConflict>> {
    let base_tree = mem_repo.find_tree(base_tree_id).map_err(Error::git)?;
    let ours_tree = mem_repo.find_tree(ours_tree_id).map_err(Error::git)?;
    let theirs_tree = mem_repo.find_tree(theirs_tree_id).map_err(Error::git)?;

    let mut by_path = BTreeMap::new();
    for conflict in conflicts {
        if !conflict.is_unresolved(TreatAsUnresolved::git()) {
            continue;
        }
        let normalized = conflict_path(conflict)?;
        let path = PathBuf::from(&normalized);
        let kind = classify_conflict(conflict);
        let base_blob = read_blob_from_tree(&base_tree, &normalized)?;
        let ours_blob = read_blob_from_tree(&ours_tree, &normalized)?;
        let theirs_blob = read_blob_from_tree(&theirs_tree, &normalized)?;
        by_path.insert(
            path.clone(),
            BranchMergeConflict {
                path,
                kind,
                base_blob,
                ours_blob,
                theirs_blob,
            },
        );
    }

    Ok(by_path.into_values().collect())
}

fn conflict_path(conflict: &Conflict) -> Result<String> {
    let raw = if !conflict.ours.location().is_empty() {
        conflict.ours.location()
    } else {
        conflict.theirs.location()
    };
    let path_str = std::str::from_utf8(raw.as_bytes())
        .map_err(|_| Error::InvalidPath(PathBuf::from("<non-utf8>")))?;
    index::normalize_relative_path(Path::new(path_str))
}

fn provisional_side_paths(conflict: &Conflict) -> Result<Vec<String>> {
    let raw_paths = match &conflict.resolution {
        Err(ResolutionFailure::OursModifiedTheirsDirectoryThenOursRenamed {
            renamed_unique_path_to_modified_blob,
        }) => vec![renamed_unique_path_to_modified_blob.as_bstr()],
        Err(ResolutionFailure::OursDirectoryTheirsNonDirectoryTheirsRenamed {
            renamed_unique_path_of_theirs,
        }) => vec![renamed_unique_path_of_theirs.as_bstr()],
        Err(ResolutionFailure::OursAddedTheirsAddedTypeMismatch {
            their_unique_location,
        }) => vec![their_unique_location.as_bstr()],
        Err(ResolutionFailure::DistinctTypes {
            our_location,
            their_location,
        }) => vec![our_location.as_bstr(), their_location.as_bstr()],
        _ => Vec::new(),
    };

    let mut normalized = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let path_str = std::str::from_utf8(raw.as_bytes())
            .map_err(|_| Error::InvalidPath(PathBuf::from("<non-utf8>")))?;
        normalized.push(index::normalize_relative_path(Path::new(path_str))?);
    }
    Ok(normalized)
}

fn classify_conflict(conflict: &Conflict) -> MergeConflictKind {
    match &conflict.resolution {
        Err(ResolutionFailure::OursModifiedTheirsDeleted)
        | Err(ResolutionFailure::OursDeletedTheirsRenamed) => MergeConflictKind::DeleteModify,
        Err(ResolutionFailure::ModeConflict { .. })
        | Err(ResolutionFailure::DistinctTypes { .. })
        | Err(ResolutionFailure::OursAddedTheirsAddedTypeMismatch { .. })
        | Err(ResolutionFailure::OursModifiedTheirsRenamedTypeMismatch)
        | Err(ResolutionFailure::OursModifiedTheirsDirectoryThenOursRenamed { .. })
        | Err(ResolutionFailure::OursDirectoryTheirsNonDirectoryTheirsRenamed { .. })
        | Err(ResolutionFailure::SubmoduleMerge)
        | Err(ResolutionFailure::SubmoduleAddAdd) => MergeConflictKind::ModeOrType,
        _ => match (&conflict.ours, &conflict.theirs) {
            (Change::Addition { .. }, Change::Addition { .. }) => MergeConflictKind::AddAdd,
            (Change::Deletion { .. }, _) | (_, Change::Deletion { .. }) => {
                MergeConflictKind::DeleteModify
            }
            _ => MergeConflictKind::Content,
        },
    }
}

fn read_blob_from_tree(tree: &gix::Tree<'_>, slash_path: &str) -> Result<Option<Vec<u8>>> {
    let Some(entry) = tree
        .lookup_entry_by_path(Path::new(slash_path))
        .map_err(Error::git)?
    else {
        return Ok(None);
    };
    match entry.mode().kind() {
        EntryKind::Blob | EntryKind::BlobExecutable => {
            let blob = entry.object().map_err(Error::git)?.into_blob();
            Ok(Some(blob.detach().data))
        }
        EntryKind::Tree | EntryKind::Link | EntryKind::Commit => Ok(None),
    }
}

fn diff_tree_paths(
    repo: &gix::Repository,
    from_tree_id: gix::ObjectId,
    to_tree_id: gix::ObjectId,
) -> Result<Vec<PathBuf>> {
    if from_tree_id == to_tree_id {
        return Ok(Vec::new());
    }
    let from_tree = repo.find_tree(from_tree_id).map_err(Error::git)?;
    let to_tree = repo.find_tree(to_tree_id).map_err(Error::git)?;
    let mut before = BTreeMap::new();
    let mut after = BTreeMap::new();
    collect_tree_entries(&from_tree, "", &mut before)?;
    collect_tree_entries(&to_tree, "", &mut after)?;

    let mut changed = BTreeSet::new();
    for path in before.keys().chain(after.keys()) {
        if before.get(path) != after.get(path) {
            changed.insert(path.clone());
        }
    }
    Ok(changed.into_iter().collect())
}

fn collect_tree_entries(
    tree: &gix::Tree<'_>,
    prefix: &str,
    out: &mut BTreeMap<PathBuf, (EntryKind, gix::ObjectId)>,
) -> Result<()> {
    for entry in tree.iter() {
        let entry = entry.map_err(Error::git)?;
        let filename = std::str::from_utf8(entry.filename().as_ref())
            .map_err(|_| Error::InvalidPath(Path::new(prefix).join("<non-utf8>")))?;
        let joined = if prefix.is_empty() {
            filename.to_owned()
        } else {
            format!("{prefix}/{filename}")
        };
        let normalized = index::normalize_relative_path(Path::new(&joined))?;
        match entry.kind() {
            EntryKind::Tree => {
                let child = entry.object().map_err(Error::git)?.into_tree();
                collect_tree_entries(&child, &normalized, out)?;
            }
            kind @ (EntryKind::Blob
            | EntryKind::BlobExecutable
            | EntryKind::Link
            | EntryKind::Commit) => {
                out.insert(PathBuf::from(normalized), (kind, entry.object_id()));
            }
        }
    }
    Ok(())
}

fn publish_fast_forward_ref(
    repository: &Repository,
    ours_oid: gix::ObjectId,
    theirs_oid: gix::ObjectId,
    expected_target_branch: &str,
    source_branch: &str,
) -> Result<RevisionId> {
    let committer = repository
        .inner
        .committer()
        .ok_or_else(|| Error::Git("committer identity is not configured".to_owned()))?
        .map_err(Error::git)?;
    let log_message = format!("merge {source_branch}: Fast-forward").into();
    commit::update_head_ref_checked(
        repository,
        theirs_oid,
        Some(ours_oid),
        Some(expected_target_branch),
        log_message,
        committer,
    )
}

fn checkout_tree_into_worktree(
    repository: &mut Repository,
    target_tree_id: gix::ObjectId,
) -> Result<()> {
    let workdir = repository
        .inner
        .workdir()
        .ok_or(Error::MissingWorktree)?
        .to_path_buf();

    let current_index = index::open_live_index(&repository.inner)?;
    let current_paths = current_index
        .entries_with_paths_by_filter_map(|path, _| {
            std::str::from_utf8(path.as_bytes()).ok().map(PathBuf::from)
        })
        .map(|(_, path)| path)
        .collect::<Vec<_>>();

    let target_index = repository
        .inner
        .index_from_tree(&target_tree_id)
        .map_err(Error::git)?;
    let target_paths = target_index
        .entries_with_paths_by_filter_map(|path, _| {
            std::str::from_utf8(path.as_bytes()).ok().map(PathBuf::from)
        })
        .map(|(_, path)| path)
        .collect::<HashSet<_>>();

    for path in current_paths {
        if !target_paths.contains(&path) {
            let full_path = workdir.join(path);
            match fs::remove_file(&full_path) {
                Ok(()) => prune_empty_parent_dirs(&workdir, &full_path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::git(error)),
            }
        }
    }

    let (mut index_state, index_path) = target_index.into_parts();
    let mut options = repository
        .inner
        .checkout_options(gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping)
        .map_err(Error::git)?;
    options.filters = gix::filter::plumbing::Pipeline::new(
        Default::default(),
        repository.inner.object_hash(),
        Default::default(),
    );
    options.overwrite_existing = true;
    options.keep_going = false;

    let outcome = gix::worktree::state::checkout(
        &mut index_state,
        &workdir,
        repository
            .inner
            .objects
            .clone()
            .into_arc()
            .map_err(Error::git)?,
        &gix::progress::Discard,
        &gix::progress::Discard,
        &AtomicBool::new(false),
        options,
    )
    .map_err(|error| Error::Checkout(error.to_string()))?;
    if !outcome.collisions.is_empty() || !outcome.errors.is_empty() {
        return Err(Error::Checkout(format!(
            "{} collision(s), {} file error(s)",
            outcome.collisions.len(),
            outcome.errors.len()
        )));
    }

    let mut written_index = gix::index::File::from_state(index_state, index_path);
    written_index
        .write(
            gix::index::write::Options::default(),
            repository.inner.refs.shared_repository_permissions,
        )
        .map_err(Error::git)?;
    Ok(())
}

fn prune_empty_parent_dirs(workdir: &Path, removed_file: &Path) {
    let mut current = removed_file.parent();
    while let Some(dir) = current {
        if dir == workdir || !dir.starts_with(workdir) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}
