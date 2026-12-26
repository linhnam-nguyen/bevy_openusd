use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use gix::bstr::ByteSlice;
use gix::object::tree::EntryKind;
use gix::objs::Commit;
use gix::refs::FullName;
use gix::refs::Target;
use gix::refs::transaction::Change;
use gix::refs::transaction::LogChange;
use gix::refs::transaction::PreviousValue;
use gix::refs::transaction::RefEdit;
use gix::refs::transaction::RefLog;

use crate::Error;
use crate::GitRepository;
use crate::IndexSnapshot;
use crate::Repository;
use crate::Result;
use crate::RevisionId;
use crate::index;
use crate::index::TreeEntryRecord;

/// Input to the whole-tree Git commit transaction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitRequest {
    pub message: String,
    pub source_directory: PathBuf,
}

impl CommitRequest {
    pub fn new(message: impl Into<String>, source_directory: impl Into<PathBuf>) -> Self {
        Self {
            message: message.into(),
            source_directory: source_directory.into(),
        }
    }
}

/// Input to a scoped Git commit transaction with optimistic concurrency checks
/// and selective `.git/index` reconciliation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedCommitRequest {
    pub message: String,
    pub source_directory: PathBuf,
    pub committed_paths: BTreeSet<PathBuf>,
    pub expected_head: Option<RevisionId>,
    pub expected_branch: Option<String>,
    pub expected_index_fingerprint: String,
}

/// Result of a published scoped Git commit transaction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedCommitResult {
    pub revision: RevisionId,
    pub changed_paths: Vec<PathBuf>,
}

pub(crate) fn create_commit(
    repository: &mut Repository,
    request: CommitRequest,
) -> Result<RevisionId> {
    let message = validate_and_normalize_message(request.message)?;
    if !request.source_directory.is_dir() {
        return Err(Error::InvalidSourceDirectory(request.source_directory));
    }

    let snapshot = repository.index_snapshot()?;
    if snapshot.has_conflicts() {
        return Err(Error::ConflictedIndex(snapshot.conflicted_paths));
    }

    let expected_head = repository.head()?.map(|revision| revision.id().clone());
    let expected_branch = repository.current_branch()?;
    let base_records = index::head_tree_records(repository)?;

    let mut candidate_records = BTreeMap::new();
    let tree_id = write_source_tree(
        &repository.inner,
        &request.source_directory,
        "",
        SourceTreeBlobMode::Commit {
            committed_scope: None,
            snapshot: &snapshot,
            base_records: &base_records,
        },
        &mut candidate_records,
    )?;

    let revision = publish_commit_ref(
        repository,
        &message,
        tree_id,
        expected_head.as_ref(),
        expected_branch.as_deref(),
    )?;

    let mut index = repository
        .inner
        .index_from_tree(&tree_id)
        .map_err(|error| Error::PostCommitIndexReconcileFailed {
            revision: revision.clone(),
            detail: error.to_string(),
        })?;
    index
        .write(
            gix::index::write::Options::default(),
            repository.inner.refs.shared_repository_permissions,
        )
        .map_err(|error| Error::PostCommitIndexReconcileFailed {
            revision: revision.clone(),
            detail: error.to_string(),
        })?;

    Ok(revision)
}

pub(crate) fn create_scoped_commit(
    repository: &mut Repository,
    request: ScopedCommitRequest,
) -> Result<ScopedCommitResult> {
    let message = validate_and_normalize_message(request.message)?;
    if !request.source_directory.is_dir() {
        return Err(Error::InvalidSourceDirectory(request.source_directory));
    }
    if request.committed_paths.is_empty() {
        return Err(Error::NothingToCommit);
    }

    let mut committed_paths = BTreeSet::new();
    for path in &request.committed_paths {
        committed_paths.insert(index::normalize_relative_path(path)?);
    }

    let snapshot = repository.index_snapshot()?;
    if snapshot.has_conflicts() {
        return Err(Error::ConflictedIndex(snapshot.conflicted_paths));
    }

    let current_head = repository.head()?.map(|revision| revision.id().clone());
    if current_head != request.expected_head {
        return Err(Error::ConcurrentChange(format!(
            "HEAD moved from {:?} to {:?}",
            request.expected_head, current_head
        )));
    }

    let current_branch = repository.current_branch()?;
    if current_branch != request.expected_branch {
        return Err(Error::ConcurrentChange(format!(
            "active branch changed from {:?} to {:?}",
            request.expected_branch, current_branch
        )));
    }

    if snapshot.fingerprint != request.expected_index_fingerprint {
        return Err(Error::ConcurrentChange(
            "Git index changed after snapshot".to_owned(),
        ));
    }

    let base_records = index::head_tree_records(repository)?;
    let mut candidate_records = BTreeMap::new();
    let candidate_tree_id = write_source_tree(
        &repository.inner,
        &request.source_directory,
        "",
        SourceTreeBlobMode::Commit {
            committed_scope: Some(&committed_paths),
            snapshot: &snapshot,
            base_records: &base_records,
        },
        &mut candidate_records,
    )?;

    let mut changed_slash_paths = BTreeSet::new();
    for path in base_records.keys().chain(candidate_records.keys()) {
        if base_records.get(path) != candidate_records.get(path) {
            changed_slash_paths.insert(path.clone());
        }
    }

    if changed_slash_paths.is_empty() {
        return Err(Error::NothingToCommit);
    }

    let unauthorized_paths = changed_slash_paths
        .iter()
        .filter(|path| !committed_paths.contains(*path))
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    if !unauthorized_paths.is_empty() {
        return Err(Error::ScopeViolation(unauthorized_paths));
    }

    let revision = publish_commit_ref(
        repository,
        &message,
        candidate_tree_id,
        request.expected_head.as_ref(),
        request.expected_branch.as_deref(),
    )?;

    index::reconcile_scoped_index(
        &repository.inner,
        &changed_slash_paths,
        &candidate_records,
        Some(request.expected_index_fingerprint.as_str()),
    )
    .map_err(|detail| Error::PostCommitIndexReconcileFailed {
        revision: revision.clone(),
        detail,
    })?;

    let changed_paths = changed_slash_paths.into_iter().map(PathBuf::from).collect();
    Ok(ScopedCommitResult {
        revision,
        changed_paths,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum SourceTreeBlobMode<'a> {
    Commit {
        committed_scope: Option<&'a BTreeSet<String>>,
        snapshot: &'a IndexSnapshot,
        base_records: &'a BTreeMap<String, TreeEntryRecord>,
    },
    RegularBlobOnly,
}

pub(crate) fn validate_and_normalize_message(message: String) -> Result<String> {
    if message.trim().is_empty() {
        return Err(Error::Git("commit message must not be empty".to_owned()));
    }
    if message.ends_with('\n') {
        Ok(message)
    } else {
        Ok(format!("{message}\n"))
    }
}

fn publish_commit_ref(
    repository: &Repository,
    message: &str,
    tree_id: gix::ObjectId,
    expected_head: Option<&RevisionId>,
    expected_branch: Option<&str>,
) -> Result<RevisionId> {
    let expected_head_oid = expected_head
        .map(|id| gix::ObjectId::from_hex(id.as_str().as_bytes()).map_err(Error::git))
        .transpose()?;
    let parents: Vec<gix::ObjectId> = expected_head_oid.into_iter().collect();
    publish_commit_ref_with_parents(
        repository,
        message,
        tree_id,
        &parents,
        expected_head,
        expected_branch,
        "commit",
    )
}

pub(crate) fn publish_commit_ref_with_parents(
    repository: &Repository,
    message: &str,
    tree_id: gix::ObjectId,
    parents: &[gix::ObjectId],
    expected_head: Option<&RevisionId>,
    expected_branch: Option<&str>,
    reflog_action: &str,
) -> Result<RevisionId> {
    let author = repository
        .inner
        .author()
        .ok_or_else(|| Error::Git("author identity is not configured".to_owned()))?
        .map_err(Error::git)?;
    let committer = repository
        .inner
        .committer()
        .ok_or_else(|| Error::Git("committer identity is not configured".to_owned()))?
        .map_err(Error::git)?;

    let expected_head_oid = expected_head
        .map(|id| gix::ObjectId::from_hex(id.as_str().as_bytes()).map_err(Error::git))
        .transpose()?;

    let commit = Commit {
        tree: tree_id,
        parents: parents.iter().copied().collect(),
        author: author.into(),
        committer: committer.into(),
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    let parent_count = commit.parents.len();
    let commit_id = repository
        .inner
        .write_object(&commit)
        .map_err(Error::git)?
        .detach();

    let log_message =
        gix::reference::log::message(reflog_action, message.as_bytes().as_bstr(), parent_count);
    update_head_ref_checked(
        repository,
        commit_id,
        expected_head_oid,
        expected_branch,
        log_message,
        committer,
    )
}

pub(crate) fn update_head_ref_checked(
    repository: &Repository,
    new_commit_id: gix::ObjectId,
    expected_head_oid: Option<gix::ObjectId>,
    expected_branch: Option<&str>,
    log_message: gix::bstr::BString,
    committer: gix::actor::SignatureRef<'_>,
) -> Result<RevisionId> {
    if let Some(branch) = expected_branch {
        let full_name = format!("refs/heads/{branch}");
        let _ = FullName::try_from(full_name.as_str())
            .map_err(|_| Error::InvalidBranchName(branch.to_owned()))?;
    } else if expected_head_oid.is_none() {
        return Err(Error::UnbornHead);
    }

    let expected_previous = match expected_head_oid {
        Some(head_oid) => PreviousValue::MustExistAndMatch(Target::Object(head_oid)),
        None => PreviousValue::MustNotExist,
    };

    let head_name = FullName::try_from("HEAD").expect("HEAD is a valid reference name");
    let ref_edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: log_message,
            },
            expected: expected_previous,
            new: Target::Object(new_commit_id),
        },
        name: head_name,
        deref: expected_branch.is_some(),
    };

    let transaction = repository
        .inner
        .refs
        .transaction()
        .prepare(
            [ref_edit],
            gix::lock::acquire::Fail::Immediately,
            gix::lock::acquire::Fail::Immediately,
        )
        .map_err(|error| Error::ConcurrentChange(error.to_string()))?;

    // While `.git/HEAD.lock` (and `.git/refs/heads/<branch>.lock` when symbolic) are held by
    // the prepared transaction, re-verify that `HEAD` still targets the expected symbolic branch
    // (or stays detached). Rolling back on drift releases all locks with zero ref or reflog edits.
    let locked_branch = repository.current_branch()?;
    if locked_branch.as_deref() != expected_branch {
        let _ = transaction.rollback();
        return Err(Error::ConcurrentChange(format!(
            "HEAD changed concurrently from {expected_branch:?} to {locked_branch:?}"
        )));
    }

    transaction
        .commit(Some(committer))
        .map_err(|error| Error::ConcurrentChange(error.to_string()))?;

    Ok(RevisionId::new(new_commit_id.to_string()))
}

pub(crate) fn write_source_tree(
    repository: &gix::Repository,
    source: &Path,
    prefix: &str,
    blob_mode: SourceTreeBlobMode<'_>,
    written_entries: &mut BTreeMap<String, TreeEntryRecord>,
) -> Result<gix::ObjectId> {
    let mut entries = fs::read_dir(source)
        .map_err(Error::from)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    let mut editor = repository.empty_tree().edit().map_err(Error::git)?;
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let name_str = name
            .to_str()
            .ok_or_else(|| Error::InvalidPath(PathBuf::from(name.clone())))?;
        let joined = if prefix.is_empty() {
            name_str.to_owned()
        } else {
            format!("{prefix}/{name_str}")
        };
        let normalized = index::normalize_relative_path(Path::new(&joined))?;

        let file_type = entry.file_type().map_err(Error::from)?;
        if file_type.is_dir() {
            let child_before = written_entries.len();
            let child_tree_id =
                write_source_tree(repository, &path, &normalized, blob_mode, written_entries)?;
            if written_entries.len() > child_before {
                editor
                    .upsert(name_str, EntryKind::Tree, child_tree_id)
                    .map_err(Error::git)?;
            }
        } else if file_type.is_file() {
            let data = fs::read(&path).map_err(Error::from)?;
            let blob_id = repository.write_blob(data).map_err(Error::git)?.detach();
            let kind = match blob_mode {
                SourceTreeBlobMode::Commit {
                    committed_scope,
                    snapshot,
                    base_records,
                } => {
                    resolve_blob_kind(&normalized, &path, committed_scope, snapshot, base_records)?
                }
                SourceTreeBlobMode::RegularBlobOnly => EntryKind::Blob,
            };
            written_entries.insert(
                normalized,
                TreeEntryRecord {
                    object_id: blob_id,
                    kind,
                },
            );
            editor.upsert(name_str, kind, blob_id).map_err(Error::git)?;
        } else {
            let kind = if file_type.is_symlink() {
                "symlink"
            } else {
                "non-regular file"
            };
            return Err(Error::UnsupportedSourceEntry {
                path,
                kind: kind.to_owned(),
            });
        }
    }

    Ok(editor.write().map_err(Error::git)?.detach())
}

fn resolve_blob_kind(
    normalized_path: &str,
    source_path: &Path,
    committed_scope: Option<&BTreeSet<String>>,
    snapshot: &IndexSnapshot,
    base_records: &BTreeMap<String, TreeEntryRecord>,
) -> Result<EntryKind> {
    let in_committed_scope = committed_scope.is_none_or(|scope| scope.contains(normalized_path));
    if !in_committed_scope {
        if let Some(base_entry) = base_records.get(normalized_path) {
            return Ok(base_entry.kind);
        }
    }
    if let Some(index_entry) = snapshot.entries.get(Path::new(normalized_path)) {
        return Ok(if index_entry.executable {
            EntryKind::BlobExecutable
        } else {
            EntryKind::Blob
        });
    }
    if let Some(base_entry) = base_records.get(normalized_path) {
        return Ok(if base_entry.kind == EntryKind::BlobExecutable {
            EntryKind::BlobExecutable
        } else {
            EntryKind::Blob
        });
    }
    if is_executable_file(source_path)? {
        Ok(EntryKind::BlobExecutable)
    } else {
        Ok(EntryKind::Blob)
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::symlink_metadata(path)?;
    Ok(metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(_path: &Path) -> Result<bool> {
    Ok(false)
}
