use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use gix::bstr::BStr;
use gix::bstr::ByteSlice;
use gix::index::entry::Flags;
use gix::index::entry::Mode;
use gix::index::entry::Stage;
use gix::index::entry::Stat;
use gix::object::tree::EntryKind;
use gix::status::Item;
use gix::status::UntrackedFiles;
use gix::status::index_worktree;
use gix::status::plumbing::index_as_worktree::EntryStatus;
use gix::status::tree_index::TrackRenames;
use gix::worktree::IndexPersistedOrInMemory;

use crate::Error;
use crate::GitRepository;
use crate::Repository;
use crate::Result;
use crate::RevisionId;

/// Metadata for a single unconflicted Git index entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexEntrySnapshot {
    pub object_id: RevisionId,
    pub executable: bool,
}

/// Deterministic snapshot of the repository's `.git/index` state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexSnapshot {
    pub fingerprint: String,
    pub conflicted_paths: Vec<PathBuf>,
    pub entries: BTreeMap<PathBuf, IndexEntrySnapshot>,
}

impl IndexSnapshot {
    /// Return whether the index contains any unmerged conflict stages.
    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        !self.conflicted_paths.is_empty()
    }
}

/// Metadata for a single file entry in a Git tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeEntrySnapshot {
    pub object_id: RevisionId,
    pub executable: bool,
}

/// Authoritative dirty-path classification across `HEAD`, `.git/index`, and the working tree.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorktreePathState {
    pub staged: BTreeSet<PathBuf>,
    pub unstaged: BTreeSet<PathBuf>,
    pub untracked: BTreeSet<PathBuf>,
    pub conflicted: BTreeSet<PathBuf>,
}

impl WorktreePathState {
    /// Return the union of all staged, unstaged, untracked, and conflicted paths.
    #[must_use]
    pub fn all_dirty_paths(&self) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        paths.extend(self.staged.iter().cloned());
        paths.extend(self.unstaged.iter().cloned());
        paths.extend(self.untracked.iter().cloned());
        paths.extend(self.conflicted.iter().cloned());
        paths
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TreeEntryRecord {
    pub(crate) object_id: gix::ObjectId,
    pub(crate) kind: EntryKind,
}

impl TreeEntryRecord {
    fn to_snapshot(self) -> TreeEntrySnapshot {
        TreeEntrySnapshot {
            object_id: RevisionId::new(self.object_id.to_string()),
            executable: self.kind == EntryKind::BlobExecutable,
        }
    }
}

pub(crate) fn open_live_index(repository: &gix::Repository) -> Result<gix::index::File> {
    match repository.open_index() {
        Ok(index) => Ok(index),
        Err(error) => {
            let is_missing = error
                .downcast_any_ref::<gix::index::file::init::OpenError>()
                .is_some_and(|open_error| {
                    open_error.path == repository.index_path()
                        && open_error.source.kind() == io::ErrorKind::NotFound
                });
            if is_missing {
                Ok(gix::index::File::from_state(
                    gix::index::State::new(repository.object_hash()),
                    repository.index_path(),
                ))
            } else {
                Err(Error::git(error))
            }
        }
    }
}

pub(crate) fn normalize_relative_path(path: &Path) -> Result<String> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => {
                let text = segment
                    .to_str()
                    .ok_or_else(|| Error::InvalidPath(path.to_path_buf()))?;
                if text.is_empty() || text.contains('/') || text.contains('\\') {
                    return Err(Error::InvalidPath(path.to_path_buf()));
                }
                segments.push(text);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::InvalidPath(path.to_path_buf()));
            }
        }
    }
    if segments.is_empty() {
        return Err(Error::InvalidPath(path.to_path_buf()));
    }
    Ok(segments.join("/"))
}

fn normalize_git_bstr_path(raw_path: &BStr) -> Result<String> {
    let path_str = std::str::from_utf8(raw_path.as_bytes())
        .map_err(|_| Error::InvalidPath(PathBuf::from("<non-utf8>")))?;
    normalize_relative_path(Path::new(path_str))
}

fn index_snapshot_from_file(index: &gix::index::File) -> Result<IndexSnapshot> {
    let mut entries = BTreeMap::new();
    let mut conflicted = BTreeSet::new();
    let mut fingerprint_records: Vec<(String, u8, u32, Vec<u8>)> =
        Vec::with_capacity(index.entries().len());

    for entry in index.entries() {
        let normalized = normalize_git_bstr_path(entry.path(index))?;
        let path = PathBuf::from(&normalized);
        let stage = entry.stage();
        let stage_u8 = u8::try_from(entry.stage_raw()).map_err(Error::git)?;
        let mode_bits = entry.mode.bits();
        let oid_bytes = entry.id.as_bytes().to_vec();

        if stage == Stage::Unconflicted {
            entries.insert(
                path,
                IndexEntrySnapshot {
                    object_id: RevisionId::new(entry.id.to_string()),
                    executable: entry.mode == Mode::FILE_EXECUTABLE,
                },
            );
        } else {
            conflicted.insert(path);
        }

        fingerprint_records.push((normalized, stage_u8, mode_bits, oid_bytes));
    }

    fingerprint_records.sort();

    let mut hasher = blake3::Hasher::new();
    for (path, stage_u8, mode_bits, oid_bytes) in &fingerprint_records {
        let path_len = u64::try_from(path.len()).map_err(Error::git)?;
        let oid_len = u64::try_from(oid_bytes.len()).map_err(Error::git)?;
        hasher.update(&path_len.to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update(&[*stage_u8]);
        hasher.update(&mode_bits.to_le_bytes());
        hasher.update(&oid_len.to_le_bytes());
        hasher.update(oid_bytes);
    }

    Ok(IndexSnapshot {
        fingerprint: hasher.finalize().to_hex().to_string(),
        conflicted_paths: conflicted.into_iter().collect(),
        entries,
    })
}

pub(crate) fn index_snapshot(repository: &Repository) -> Result<IndexSnapshot> {
    let live_index = open_live_index(&repository.inner)?;
    index_snapshot_from_file(&live_index)
}

pub(crate) fn head_tree_records(
    repository: &Repository,
) -> Result<BTreeMap<String, TreeEntryRecord>> {
    let Some(head_revision) = repository.head()? else {
        return Ok(BTreeMap::new());
    };
    let commit = repository.commit_for_id(head_revision.id())?;
    let tree = commit.tree().map_err(Error::git)?;
    let mut records = BTreeMap::new();
    collect_tree_records(&tree, "", &mut records)?;
    Ok(records)
}

pub(crate) fn head_tree_entries(
    repository: &Repository,
) -> Result<BTreeMap<PathBuf, TreeEntrySnapshot>> {
    let records = head_tree_records(repository)?;
    Ok(records
        .into_iter()
        .map(|(path, record)| (PathBuf::from(path), record.to_snapshot()))
        .collect())
}

fn collect_tree_records(
    tree: &gix::Tree<'_>,
    prefix: &str,
    out: &mut BTreeMap<String, TreeEntryRecord>,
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
        let normalized = normalize_relative_path(Path::new(&joined))?;

        match entry.kind() {
            EntryKind::Tree => {
                let child_tree = entry.object().map_err(Error::git)?.into_tree();
                collect_tree_records(&child_tree, &normalized, out)?;
            }
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
                out.insert(
                    normalized,
                    TreeEntryRecord {
                        object_id: entry.object_id(),
                        kind: entry.kind(),
                    },
                );
            }
            EntryKind::Commit => {
                return Err(Error::UnsupportedEntry {
                    path: PathBuf::from(normalized),
                    kind: "submodule".to_owned(),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn worktree_path_state(repository: &Repository) -> Result<WorktreePathState> {
    if repository.inner.workdir().is_none() {
        return Err(Error::MissingWorktree);
    }

    let live_index = open_live_index(&repository.inner)?;
    let mut state = WorktreePathState::default();

    for entry in live_index.entries() {
        if entry.stage() != Stage::Unconflicted {
            let path = PathBuf::from(normalize_git_bstr_path(entry.path(&live_index))?);
            state.conflicted.insert(path);
        }
    }

    let iter = repository
        .inner
        .status(gix::progress::Discard)
        .map_err(Error::git)?
        .index(IndexPersistedOrInMemory::InMemory(live_index))
        .untracked_files(UntrackedFiles::Files)
        .index_worktree_rewrites(None)
        .tree_index_track_renames(TrackRenames::Disabled)
        .into_iter(Vec::new())
        .map_err(Error::git)?;

    for item in iter {
        let item = item.map_err(Error::git)?;
        match item {
            Item::TreeIndex(change) => {
                let path = PathBuf::from(normalize_git_bstr_path(change.location())?);
                if !state.conflicted.contains(&path) {
                    state.staged.insert(path);
                }
            }
            Item::IndexWorktree(worktree_item) => match worktree_item {
                index_worktree::Item::Modification {
                    rela_path, status, ..
                } => {
                    let path = PathBuf::from(normalize_git_bstr_path(rela_path.as_bstr())?);
                    match status {
                        EntryStatus::Conflict { .. } => {
                            state.staged.remove(&path);
                            state.conflicted.insert(path);
                        }
                        EntryStatus::Change(_) | EntryStatus::IntentToAdd => {
                            state.unstaged.insert(path);
                        }
                        EntryStatus::NeedsUpdate(_) => {}
                    }
                }
                index_worktree::Item::DirectoryContents { entry, .. } => {
                    if matches!(entry.status, gix::dir::entry::Status::Untracked) {
                        let path =
                            PathBuf::from(normalize_git_bstr_path(entry.rela_path.as_bstr())?);
                        state.untracked.insert(path);
                    }
                }
                index_worktree::Item::Rewrite {
                    source,
                    dirwalk_entry,
                    ..
                } => {
                    let source_path = PathBuf::from(normalize_git_bstr_path(source.rela_path())?);
                    let dest_path =
                        PathBuf::from(normalize_git_bstr_path(dirwalk_entry.rela_path.as_bstr())?);
                    state.unstaged.insert(source_path);
                    state.untracked.insert(dest_path);
                }
            },
        }
    }

    Ok(state)
}

pub(crate) fn reconcile_scoped_index(
    repository: &gix::Repository,
    changed_paths: &BTreeSet<String>,
    committed_tree_entries: &BTreeMap<String, TreeEntryRecord>,
    expected_index_fingerprint: Option<&str>,
) -> std::result::Result<(), String> {
    let live_index = open_live_index(repository).map_err(|error| error.to_string())?;
    let live_snapshot = index_snapshot_from_file(&live_index).map_err(|error| error.to_string())?;
    if live_snapshot.has_conflicts() {
        return Err("Git index contains unresolved conflicts".to_owned());
    }
    if expected_index_fingerprint.is_some_and(|expected| live_snapshot.fingerprint != expected) {
        return Err("Git index changed concurrently before reconciliation".to_owned());
    }

    let (mut state, index_path) = live_index.into_parts();

    state.remove_entries(|_, path, _| {
        std::str::from_utf8(path.as_bytes())
            .ok()
            .is_some_and(|path_str| changed_paths.contains(path_str))
    });

    let workdir = repository.workdir();
    let object_hash = repository.object_hash();

    for path in changed_paths {
        let Some(record) = committed_tree_entries.get(path) else {
            continue;
        };
        let mode = match record.kind {
            EntryKind::Blob => Mode::FILE,
            EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
            EntryKind::Link => Mode::SYMLINK,
            EntryKind::Tree | EntryKind::Commit => {
                return Err(format!("unsupported committed entry kind at {path}"));
            }
        };
        let stat = worktree_stat_if_blob_matches(workdir, path, object_hash, record.object_id);
        state.dangerously_push_entry(
            stat,
            record.object_id,
            Flags::from_stage(Stage::Unconflicted),
            mode,
            path.as_bytes().as_bstr(),
        );
    }

    state.sort_entries();
    state.remove_tree();

    let mut updated_index = gix::index::File::from_state(state, index_path);
    updated_index
        .write(
            gix::index::write::Options::default(),
            repository.refs.shared_repository_permissions,
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn worktree_stat_if_blob_matches(
    workdir: Option<&Path>,
    slash_path: &str,
    object_hash: gix::hash::Kind,
    committed_oid: gix::ObjectId,
) -> Stat {
    let Some(workdir) = workdir else {
        return Stat::default();
    };
    let mut file_path = workdir.to_path_buf();
    for segment in slash_path.split('/') {
        file_path.push(segment);
    }
    let Ok(metadata) = gix::index::fs::Metadata::from_path_no_follow(&file_path) else {
        return Stat::default();
    };
    if metadata.is_dir() || metadata.is_symlink() {
        return Stat::default();
    }
    let Ok(bytes) = fs::read(&file_path) else {
        return Stat::default();
    };
    let Ok(worktree_oid) = gix::objs::compute_hash(object_hash, gix::objs::Kind::Blob, &bytes)
    else {
        return Stat::default();
    };
    if worktree_oid != committed_oid {
        return Stat::default();
    }
    Stat::from_fs(&metadata).unwrap_or_default()
}
