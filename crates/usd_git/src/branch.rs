use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use gix::bstr::ByteSlice;
use gix::refs::FullName;
use gix::refs::Target;
use gix::refs::file::transaction::prepare::MustNotExist;
use gix::refs::transaction::Change;
use gix::refs::transaction::LogChange;
use gix::refs::transaction::PreviousValue;
use gix::refs::transaction::RefEdit;
use gix::refs::transaction::RefLog;

use crate::BranchInfo;
use crate::Error;
use crate::GitRepository;
use crate::Repository;
use crate::Result;
use crate::RevisionId;
use crate::index;

/// A validated local branch name. Remote and repository-ref syntax never
/// crosses this boundary.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BranchName(String);

impl BranchName {
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let full_name = format!("refs/heads/{name}");
        let valid = !name.is_empty()
            && !name.starts_with('-')
            && FullName::try_from(full_name.as_str()).is_ok()
            && gix::validate::reference::branch_name(full_name.as_bytes().as_bstr()).is_ok();
        if !valid {
            return Err(Error::InvalidBranchName(name));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkingTreeStatus {
    pub dirty: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchSwitchOutcome {
    Unchanged { branch: String },
    Switched { from: Option<String>, to: String },
}

pub(crate) fn working_tree_status(repository: &Repository) -> Result<WorkingTreeStatus> {
    let path_state = index::worktree_path_state(repository)?;
    Ok(WorkingTreeStatus {
        dirty: !path_state.all_dirty_paths().is_empty(),
    })
}

pub(crate) fn changed_paths_between(
    repository: &Repository,
    from: &RevisionId,
    to: &RevisionId,
) -> Result<Vec<PathBuf>> {
    if from == to {
        return Ok(Vec::new());
    }
    let mut before = BTreeMap::new();
    let mut after = BTreeMap::new();
    collect_tree_ids(
        &repository.commit_for_id(from)?.tree().map_err(Error::git)?,
        Path::new(""),
        &mut before,
    )?;
    collect_tree_ids(
        &repository.commit_for_id(to)?.tree().map_err(Error::git)?,
        Path::new(""),
        &mut after,
    )?;
    let mut paths = BTreeSet::new();
    for path in before.keys().chain(after.keys()) {
        if before.get(path) != after.get(path) {
            paths.insert(path.clone());
        }
    }
    Ok(paths.into_iter().collect())
}

fn collect_tree_ids(
    tree: &gix::Tree<'_>,
    relative: &Path,
    out: &mut BTreeMap<PathBuf, gix::ObjectId>,
) -> Result<()> {
    for entry in tree.iter() {
        let entry = entry.map_err(Error::git)?;
        let filename = std::str::from_utf8(entry.filename().as_ref())
            .map_err(|_| Error::InvalidPath(relative.join("<non-utf8>")))?;
        let path = relative.join(filename);
        match entry.kind() {
            gix::object::tree::EntryKind::Tree => {
                collect_tree_ids(&entry.object().map_err(Error::git)?.into_tree(), &path, out)?;
            }
            gix::object::tree::EntryKind::Blob
            | gix::object::tree::EntryKind::BlobExecutable
            | gix::object::tree::EntryKind::Link
            | gix::object::tree::EntryKind::Commit => {
                out.insert(path, entry.object_id());
            }
        }
    }
    Ok(())
}

pub(crate) fn create_branch(repository: &mut Repository, name: &BranchName) -> Result<BranchInfo> {
    let Some(head_revision) = repository.head()? else {
        return Err(Error::UnbornHead);
    };
    let head_oid =
        gix::ObjectId::from_hex(head_revision.id().as_str().as_bytes()).map_err(Error::git)?;

    let target_full_name = branch_full_name(name)?;
    if repository
        .inner
        .try_find_reference(&target_full_name)
        .map_err(Error::git)?
        .is_some()
    {
        return Err(Error::BranchAlreadyExists(name.as_str().to_owned()));
    }

    let log_message = format!("branch: Created from HEAD ({})", head_revision.id());
    repository
        .inner
        .edit_reference(RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: log_message.into(),
                },
                expected: PreviousValue::MustNotExist,
                new: Target::Object(head_oid),
            },
            name: target_full_name,
            deref: false,
        })
        .map_err(|error| {
            if error.downcast_any_ref::<MustNotExist>().is_some() {
                Error::BranchAlreadyExists(name.as_str().to_owned())
            } else {
                Error::git(error)
            }
        })?;

    Ok(BranchInfo {
        name: name.as_str().to_owned(),
        tip: head_revision.id().clone(),
        is_current: false,
    })
}

pub(crate) fn delete_branch(repository: &mut Repository, name: &BranchName) -> Result<()> {
    let current = repository.current_branch()?;
    if current.as_deref() == Some(name.as_str()) {
        return Err(Error::CannotDeleteCurrentBranch(name.as_str().to_owned()));
    }

    let target_full_name = branch_full_name(name)?;
    if repository
        .inner
        .try_find_reference(&target_full_name)
        .map_err(Error::git)?
        .is_none()
    {
        return Err(Error::BranchNotFound(name.as_str().to_owned()));
    }

    repository
        .inner
        .edit_reference(RefEdit {
            change: Change::Delete {
                expected: PreviousValue::MustExist,
                log: RefLog::AndReference,
            },
            name: target_full_name,
            deref: false,
        })
        .map_err(|error| {
            if error.is_not_found() {
                Error::BranchNotFound(name.as_str().to_owned())
            } else {
                Error::git(error)
            }
        })?;

    Ok(())
}

pub(crate) fn switch_branch(
    repository: &mut Repository,
    name: &BranchName,
) -> Result<BranchSwitchOutcome> {
    let snapshot = index::index_snapshot(repository)?;
    if snapshot.has_conflicts() {
        return Err(Error::ConflictedIndex(snapshot.conflicted_paths));
    }

    let from = repository.current_branch()?;
    if from.as_deref() == Some(name.as_str()) {
        return Ok(BranchSwitchOutcome::Unchanged {
            branch: name.as_str().to_owned(),
        });
    }
    if working_tree_status(repository)?.dirty {
        return Err(Error::DirtyWorkingTree);
    }

    let target_full_name = branch_full_name(name)?;
    let mut target = repository
        .inner
        .find_reference(&target_full_name)
        .map_err(|_| Error::BranchNotFound(name.as_str().to_owned()))?;
    let target_commit = target.peel_to_commit().map_err(Error::git)?;
    let target_tree = target_commit.tree_id().map_err(Error::git)?;
    let workdir = repository.inner.workdir().ok_or(Error::MissingWorktree)?;
    let current_index = index::open_live_index(&repository.inner)?;
    let current_paths = current_index
        .entries_with_paths_by_filter_map(|path, _| {
            std::str::from_utf8(path.as_bytes()).ok().map(PathBuf::from)
        })
        .map(|(_, path)| path)
        .collect::<Vec<_>>();

    let target_index = repository
        .inner
        .index_from_tree(&target_tree)
        .map_err(Error::git)?;
    let target_paths = target_index
        .entries_with_paths_by_filter_map(|path, _| {
            std::str::from_utf8(path.as_bytes()).ok().map(PathBuf::from)
        })
        .map(|(_, path)| path)
        .collect::<HashSet<_>>();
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
    options.overwrite_existing = false;
    options.keep_going = false;
    let outcome = gix::worktree::state::checkout(
        &mut index_state,
        workdir,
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

    for path in current_paths {
        if !target_paths.contains(&path) {
            let path = workdir.join(path);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::git(error)),
            }
        }
    }

    let mut written_index = gix::index::File::from_state(index_state, index_path);
    written_index
        .write(
            gix::index::write::Options::default(),
            repository.inner.refs.shared_repository_permissions,
        )
        .map_err(Error::git)?;

    let head = repository
        .inner
        .find_reference("HEAD")
        .map_err(Error::git)?;
    let previous_head = head.inner().target.clone();
    repository
        .inner
        .edit_reference(RefEdit {
            change: Change::Update {
                log: Default::default(),
                expected: PreviousValue::MustExistAndMatch(previous_head),
                new: Target::Symbolic(target_full_name),
            },
            name: FullName::try_from("HEAD").expect("HEAD is a valid reference"),
            deref: false,
        })
        .map_err(Error::git)?;

    Ok(BranchSwitchOutcome::Switched {
        from,
        to: name.as_str().to_owned(),
    })
}

fn branch_full_name(name: &BranchName) -> Result<FullName> {
    let full_name = format!("refs/heads/{}", name.as_str());
    FullName::try_from(full_name.as_str())
        .map_err(|_| Error::InvalidBranchName(name.as_str().to_owned()))
}
