use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use gix::bstr::ByteSlice;
use gix::object::tree::EntryKind;
use gix::revision::walk::{CommitTimeOrder, Sorting};

use crate::BranchInfo;
use crate::BranchMergeCandidate;
use crate::BranchName;
use crate::BranchSwitchOutcome;
use crate::CommitInfo;
use crate::CommitRequest;
use crate::CommitSignature;
use crate::DagPage;
use crate::Error;
use crate::IndexSnapshot;
use crate::MaterializedRevision;
use crate::MergeConflictChoice;
use crate::PublishBranchMergeRequest;
use crate::PublishBranchMergeResult;
use crate::Result;
use crate::Revision;
use crate::RevisionId;
use crate::RevisionSpec;
use crate::ScopedCommitRequest;
use crate::ScopedCommitResult;
use crate::SourceSnapshotRef;
use crate::SourceSnapshotVerification;
use crate::TagInfo;
use crate::TreeEntrySnapshot;
use crate::WorkingTreeStatus;
use crate::WorktreePathState;
use crate::branch;
use crate::commit;
use crate::index;
use crate::merge;
use crate::source_snapshot;

/// The Git boundary used by the rest of USDHub.
pub trait GitRepository {
    fn resolve_revision(&self, spec: &RevisionSpec) -> Result<Revision>;

    fn head(&self) -> Result<Option<Revision>>;

    /// Return the symbolic current branch, including an unborn branch.
    fn current_branch(&self) -> Result<Option<String>>;

    /// List local branches in stable name order.
    fn branches(&self) -> Result<Vec<BranchInfo>>;

    /// List local tags peeled to their target commits in deterministic `(name, target)` order.
    fn tags(&self) -> Result<Vec<TagInfo>>;

    /// Return whether the tracked worktree or index differs from HEAD.
    fn is_dirty(&self) -> Result<bool>;

    /// Return authoritative working-tree state, including non-ignored
    /// untracked files.
    fn working_tree_status(&self) -> Result<WorkingTreeStatus>;

    /// Return a deterministic snapshot of the live `.git/index`, including
    /// any unmerged conflict paths.
    fn index_snapshot(&self) -> Result<IndexSnapshot>;

    /// Return all blob, executable, and symlink entries in the `HEAD` tree,
    /// or an empty map when `HEAD` is unborn. Fails closed on submodules.
    fn head_tree_entries(&self) -> Result<BTreeMap<PathBuf, TreeEntrySnapshot>>;

    /// Compute the Git blob object ID for `bytes` using the repository's object hash.
    fn blob_id_for_bytes(&self, bytes: &[u8]) -> Result<RevisionId>;

    /// Read the raw blob bytes at `relative_path` in `revision`, or return `Ok(None)`
    /// when the path does not exist as a blob in that tree.
    fn read_blob_at_revision(
        &self,
        revision: &RevisionId,
        relative_path: &Path,
    ) -> Result<Option<Vec<u8>>>;

    /// Enumerate staged, unstaged, non-ignored untracked, and conflicted paths.
    fn worktree_path_state(&self) -> Result<WorktreePathState>;

    /// Create a new local branch at the current `HEAD` commit without checking
    /// it out.
    fn create_branch(&mut self, name: &BranchName) -> Result<BranchInfo>;

    /// Delete an existing local branch that is not currently checked out.
    fn delete_branch(&mut self, name: &BranchName) -> Result<()>;

    /// Switch to an existing local branch without fetching, creating,
    /// stashing, discarding, or force-overwriting user work.
    fn switch_branch(&mut self, name: &BranchName) -> Result<BranchSwitchOutcome>;

    /// Return whether the Git index tracks any path below `prefix`.
    ///
    /// The prefix uses Git's repository-relative slash-separated path format.
    fn has_tracked_path_prefix(&self, prefix: &str) -> Result<bool>;

    /// Return tracked paths whose Git object identity differs between two commits.
    fn changed_paths_between(&self, from: &RevisionId, to: &RevisionId) -> Result<Vec<PathBuf>>;

    fn read_commit(&self, id: &RevisionId) -> Result<CommitInfo>;

    /// Return at most `limit` commits reachable from `id`, newest first.
    ///
    /// The requested commit is included as the first entry when `limit` is
    /// non-zero. Merge histories are traversed through all parents.
    fn history(&self, id: &RevisionId, limit: usize) -> Result<Vec<CommitInfo>>;

    /// Walk commits reachable from `tips` in deterministic newest-first order
    /// with immutable-anchor cursor pagination.
    fn dag_history_page(
        &self,
        tips: &[RevisionId],
        cursor: Option<&str>,
        page_size: usize,
    ) -> Result<DagPage>;

    fn materialize_revision(
        &self,
        id: &RevisionId,
        destination: &Path,
    ) -> Result<MaterializedRevision>;

    fn create_commit(&mut self, request: CommitRequest) -> Result<RevisionId>;

    /// Publish a scoped commit with optimistic concurrency validation and
    /// selective `.git/index` reconciliation that leaves unrelated index
    /// entries untouched.
    fn create_scoped_commit(&mut self, request: ScopedCommitRequest) -> Result<ScopedCommitResult>;

    /// Create an immutable orphan commit and protected source snapshot reference
    /// under `refs/nemeton/sources/<model_id>/<snapshot_id>` without modifying
    /// `HEAD`, local branches, `.git/index`, or the working tree.
    fn create_source_snapshot(
        &mut self,
        model_id: &str,
        source_directory: &Path,
        provenance_message: &str,
    ) -> Result<SourceSnapshotRef>;

    /// Verify that a protected source snapshot reference exists, resolves to
    /// `expected_snapshot_id`, and has a complete readable tree in the object database.
    fn verify_source_snapshot(
        &self,
        ref_name: &str,
        expected_snapshot_id: &RevisionId,
    ) -> Result<SourceSnapshotVerification>;

    /// Verify and materialize a protected source snapshot tree read-only into an
    /// empty destination directory in a single object-database pass.
    fn materialize_source_snapshot(
        &self,
        ref_name: &str,
        expected_snapshot_id: &RevisionId,
        destination: &Path,
    ) -> Result<MaterializedRevision>;

    /// Plan a local branch merge of `source_branch` into the currently checked out
    /// branch and materialize the candidate into `destination` when clean or fully
    /// resolved, in a single in-memory merge pass without mutating `HEAD`, `.git/index`,
    /// the working tree, or on-disk objects.
    fn prepare_branch_merge_candidate(
        &self,
        source_branch: &BranchName,
        resolutions: Option<&BTreeMap<PathBuf, MergeConflictChoice>>,
        destination: &Path,
    ) -> Result<BranchMergeCandidate>;

    /// Atomically publish a planned local branch merge (fast-forward or 2-parent merge commit)
    /// and synchronize the working tree and `.git/index`.
    fn publish_branch_merge(
        &mut self,
        request: PublishBranchMergeRequest,
    ) -> Result<PublishBranchMergeResult>;
}

/// A repository opened through the private `gix` implementation.
pub struct Repository {
    pub(crate) inner: gix::Repository,
}

impl Repository {
    /// Initialize an empty worktree repository with the configured default
    /// branch and no initial commit.
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        let inner = gix::init(path.as_ref()).map_err(Error::git)?;
        Ok(Self { inner })
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let inner = gix::open(path.as_ref()).map_err(Error::git)?;
        Ok(Self { inner })
    }

    /// Return the working-tree root used to resolve paths for read-only
    /// history materialization.
    pub fn work_dir(&self) -> Option<&Path> {
        self.inner.workdir()
    }

    fn commit_for_spec(&self, spec: &str) -> Result<gix::Commit<'_>> {
        let id = self.inner.rev_parse_single(spec).map_err(Error::git)?;
        self.inner.find_commit(id.detach()).map_err(Error::git)
    }

    pub(crate) fn commit_for_id(&self, id: &RevisionId) -> Result<gix::Commit<'_>> {
        self.commit_for_spec(id.as_str())
    }

    fn revision_from_commit(commit: &gix::Commit<'_>) -> Revision {
        Revision::from_id(RevisionId::new(commit.id().to_string()))
    }

    fn commit_info(&self, commit: gix::Commit<'_>) -> Result<CommitInfo> {
        let id = RevisionId::new(commit.id().to_string());
        let decoded = commit.decode().map_err(Error::git)?;
        let author = signature(decoded.author().map_err(Error::git)?)?;
        let committer = signature(decoded.committer().map_err(Error::git)?)?;
        let message = String::from_utf8_lossy(decoded.message.as_ref()).into_owned();
        let parents = decoded
            .parents()
            .map(|parent| RevisionId::new(parent.to_string()))
            .collect();
        let tree_id = RevisionId::new(decoded.tree().to_string());

        Ok(CommitInfo {
            id,
            tree_id,
            parents,
            author,
            committer,
            message,
        })
    }

    fn resolve_anchor_tips(&self, tips: &[RevisionId]) -> Result<(Vec<gix::ObjectId>, String)> {
        let mut unique_tips: Vec<&RevisionId> = tips.iter().collect();
        unique_tips.sort();
        unique_tips.dedup();

        let mut resolved: Vec<(RevisionId, gix::ObjectId)> = Vec::with_capacity(unique_tips.len());
        for tip in unique_tips {
            let commit = self.commit_for_id(tip)?;
            let oid = commit.id().detach();
            resolved.push((RevisionId::new(oid.to_string()), oid));
        }
        Ok(canonicalize_anchor_tips(resolved))
    }

    fn parse_dag_cursor(&self, raw: &str) -> Result<(usize, Vec<gix::ObjectId>, String)> {
        let Some((version, rest)) = raw.split_once(':') else {
            return Err(Error::InvalidRevisionSpec(raw.to_owned()));
        };
        let Some((offset_str, tips_csv)) = rest.split_once(':') else {
            return Err(Error::InvalidRevisionSpec(raw.to_owned()));
        };
        if version != "v1" || tips_csv.is_empty() {
            return Err(Error::InvalidRevisionSpec(raw.to_owned()));
        }
        let offset: usize = offset_str
            .parse()
            .map_err(|_| Error::InvalidRevisionSpec(raw.to_owned()))?;
        if offset == 0 {
            return Err(Error::InvalidRevisionSpec(raw.to_owned()));
        }

        let mut resolved: Vec<(RevisionId, gix::ObjectId)> = Vec::new();
        for raw_tip in tips_csv.split(',') {
            if raw_tip.is_empty() {
                return Err(Error::InvalidRevisionSpec(raw.to_owned()));
            }
            let oid = gix::ObjectId::from_hex(raw_tip.as_bytes())
                .map_err(|_| Error::InvalidRevisionSpec(raw.to_owned()))?;
            let tip_id = RevisionId::new(oid.to_string());
            let commit = self
                .commit_for_id(&tip_id)
                .map_err(|_| Error::InvalidRevisionSpec(raw.to_owned()))?;
            let commit_oid = commit.id().detach();
            resolved.push((RevisionId::new(commit_oid.to_string()), commit_oid));
        }
        let (anchor_oids, canonical_csv) = canonicalize_anchor_tips(resolved);
        Ok((offset, anchor_oids, canonical_csv))
    }
}

fn canonicalize_anchor_tips(
    mut resolved: Vec<(RevisionId, gix::ObjectId)>,
) -> (Vec<gix::ObjectId>, String) {
    resolved.sort_by(|left, right| left.0.cmp(&right.0));
    resolved.dedup_by(|left, right| left.0 == right.0);

    let tips_csv = resolved
        .iter()
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let anchor_oids = resolved.into_iter().map(|(_, oid)| oid).collect();
    (anchor_oids, tips_csv)
}

fn signature(value: gix::actor::SignatureRef<'_>) -> Result<CommitSignature> {
    let actor = value.actor();
    let time = value.time().map_err(Error::git)?;
    Ok(CommitSignature {
        name: String::from_utf8_lossy(actor.name.as_ref()).into_owned(),
        email: String::from_utf8_lossy(actor.email.as_ref()).into_owned(),
        time_seconds: time.seconds,
        time_offset_seconds: time.offset,
    })
}

impl GitRepository for Repository {
    fn resolve_revision(&self, spec: &RevisionSpec) -> Result<Revision> {
        if spec.as_str().is_empty() {
            return Err(Error::InvalidRevisionSpec(String::new()));
        }
        Ok(Self::revision_from_commit(
            &self.commit_for_spec(spec.as_str())?,
        ))
    }

    fn head(&self) -> Result<Option<Revision>> {
        match self.inner.head_commit() {
            Ok(commit) => Ok(Some(Self::revision_from_commit(&commit))),
            Err(error) => {
                let is_unborn = self.inner.head_ref().map_err(Error::git)?.is_none();
                if is_unborn {
                    Ok(None)
                } else {
                    Err(Error::git(error))
                }
            }
        }
    }

    fn current_branch(&self) -> Result<Option<String>> {
        let name = self.inner.head_name().map_err(Error::git)?;
        Ok(name.map(|name| String::from_utf8_lossy(name.shorten()).into_owned()))
    }

    fn branches(&self) -> Result<Vec<BranchInfo>> {
        let current_name = self.current_branch()?;
        let mut branches = Vec::new();
        for reference in self
            .inner
            .references()
            .map_err(Error::git)?
            .local_branches()
            .map_err(Error::git)?
        {
            let mut reference = reference.map_err(Error::git)?;
            let name = String::from_utf8_lossy(reference.name().shorten()).into_owned();
            let tip = RevisionId::new(reference.peel_to_id().map_err(Error::git)?.to_string());
            let is_current = current_name.as_deref() == Some(name.as_str());
            branches.push(BranchInfo {
                name,
                tip,
                is_current,
            });
        }
        branches.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(branches)
    }

    fn tags(&self) -> Result<Vec<TagInfo>> {
        let mut tags = Vec::new();
        for reference in self
            .inner
            .references()
            .map_err(Error::git)?
            .tags()
            .map_err(Error::git)?
        {
            let mut reference = reference.map_err(Error::git)?;
            let name = String::from_utf8_lossy(reference.name().shorten()).into_owned();
            let peeled = reference.peel_to_id().map_err(Error::git)?;
            let header = self
                .inner
                .find_header(peeled.detach())
                .map_err(Error::git)?;
            if header.kind() != gix::objs::Kind::Commit {
                continue;
            }
            let commit = self
                .inner
                .find_commit(peeled.detach())
                .map_err(Error::git)?;
            tags.push(TagInfo {
                name,
                target: RevisionId::new(commit.id().to_string()),
            });
        }
        tags.sort_by(|left, right| (&left.name, &left.target).cmp(&(&right.name, &right.target)));
        Ok(tags)
    }

    fn is_dirty(&self) -> Result<bool> {
        self.working_tree_status().map(|status| status.dirty)
    }

    fn working_tree_status(&self) -> Result<WorkingTreeStatus> {
        branch::working_tree_status(self)
    }

    fn index_snapshot(&self) -> Result<IndexSnapshot> {
        index::index_snapshot(self)
    }

    fn head_tree_entries(&self) -> Result<BTreeMap<PathBuf, TreeEntrySnapshot>> {
        index::head_tree_entries(self)
    }

    fn blob_id_for_bytes(&self, bytes: &[u8]) -> Result<RevisionId> {
        let oid = gix::objs::compute_hash(self.inner.object_hash(), gix::objs::Kind::Blob, bytes)
            .map_err(Error::git)?;
        Ok(RevisionId::new(oid.to_string()))
    }

    fn read_blob_at_revision(
        &self,
        revision: &RevisionId,
        relative_path: &Path,
    ) -> Result<Option<Vec<u8>>> {
        let normalized = index::normalize_relative_path(relative_path)?;
        let commit = self.commit_for_id(revision)?;
        let tree = commit.tree().map_err(Error::git)?;
        let Some(entry) = tree
            .lookup_entry_by_path(Path::new(&normalized))
            .map_err(Error::git)?
        else {
            return Ok(None);
        };
        match entry.mode().kind() {
            EntryKind::Blob | EntryKind::BlobExecutable => {
                let blob = entry.object().map_err(Error::git)?.into_blob();
                Ok(Some(blob.detach().data))
            }
            EntryKind::Tree => Ok(None),
            EntryKind::Link => Err(Error::UnsupportedEntry {
                path: PathBuf::from(normalized),
                kind: "symlink".to_owned(),
            }),
            EntryKind::Commit => Err(Error::UnsupportedEntry {
                path: PathBuf::from(normalized),
                kind: "submodule".to_owned(),
            }),
        }
    }

    fn worktree_path_state(&self) -> Result<WorktreePathState> {
        index::worktree_path_state(self)
    }

    fn create_branch(&mut self, name: &BranchName) -> Result<BranchInfo> {
        branch::create_branch(self, name)
    }

    fn delete_branch(&mut self, name: &BranchName) -> Result<()> {
        branch::delete_branch(self, name)
    }

    fn switch_branch(&mut self, name: &BranchName) -> Result<BranchSwitchOutcome> {
        branch::switch_branch(self, name)
    }

    fn has_tracked_path_prefix(&self, prefix: &str) -> Result<bool> {
        let prefix = format!("{}/", prefix.trim_end_matches('/'));
        let live_index = index::open_live_index(&self.inner)?;
        Ok(live_index
            .entries_with_paths_by_filter_map(|path, _| {
                path.as_bytes().starts_with(prefix.as_bytes()).then_some(())
            })
            .next()
            .is_some())
    }

    fn changed_paths_between(&self, from: &RevisionId, to: &RevisionId) -> Result<Vec<PathBuf>> {
        branch::changed_paths_between(self, from, to)
    }

    fn read_commit(&self, id: &RevisionId) -> Result<CommitInfo> {
        self.commit_info(self.commit_for_id(id)?)
    }

    fn history(&self, id: &RevisionId, limit: usize) -> Result<Vec<CommitInfo>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let tip = self.commit_for_id(id)?;
        let walk = self
            .inner
            .rev_walk([tip.id().detach()])
            .all()
            .map_err(Error::git)?;
        walk.take(limit)
            .map(|entry| {
                let info = entry.map_err(Error::git)?;
                self.commit_info(info.object().map_err(Error::git)?)
            })
            .collect()
    }

    fn dag_history_page(
        &self,
        tips: &[RevisionId],
        cursor: Option<&str>,
        page_size: usize,
    ) -> Result<DagPage> {
        if page_size == 0 {
            return Ok(DagPage {
                commits: Vec::new(),
                next_cursor: None,
                has_more: false,
                total_loaded: 0,
            });
        }

        let (offset, anchor_oids, tips_csv) = match cursor {
            None => {
                if tips.is_empty() {
                    return Ok(DagPage {
                        commits: Vec::new(),
                        next_cursor: None,
                        has_more: false,
                        total_loaded: 0,
                    });
                }
                let (anchor_oids, tips_csv) = self.resolve_anchor_tips(tips)?;
                (0usize, anchor_oids, tips_csv)
            }
            Some(raw) => self.parse_dag_cursor(raw)?,
        };

        let walk = self
            .inner
            .rev_walk(anchor_oids)
            .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst))
            .all()
            .map_err(Error::git)?;

        let mut skipped = 0usize;
        let mut commits = Vec::new();
        for entry in walk {
            let info = entry.map_err(Error::git)?;
            if skipped < offset {
                skipped = skipped.saturating_add(1);
                continue;
            }
            commits.push(self.commit_info(info.object().map_err(Error::git)?)?);
            if commits.len() > page_size {
                break;
            }
        }

        let has_more = commits.len() > page_size;
        if has_more {
            commits.truncate(page_size);
        }
        let total_loaded = skipped.saturating_add(commits.len());
        let next_cursor = has_more.then(|| format!("v1:{total_loaded}:{tips_csv}"));

        Ok(DagPage {
            commits,
            next_cursor,
            has_more,
            total_loaded,
        })
    }

    fn materialize_revision(
        &self,
        id: &RevisionId,
        destination: &Path,
    ) -> Result<MaterializedRevision> {
        ensure_destination_is_empty(destination)?;
        fs::create_dir_all(destination)?;

        let commit = self.commit_for_id(id)?;
        let tree = commit.tree().map_err(Error::git)?;
        let mut file_count = 0;
        materialize_tree(&tree, destination, Path::new(""), &mut file_count)?;

        Ok(MaterializedRevision {
            revision: id.clone(),
            root: destination.to_path_buf(),
            file_count,
        })
    }

    fn create_commit(&mut self, request: CommitRequest) -> Result<RevisionId> {
        commit::create_commit(self, request)
    }

    fn create_scoped_commit(&mut self, request: ScopedCommitRequest) -> Result<ScopedCommitResult> {
        commit::create_scoped_commit(self, request)
    }

    fn create_source_snapshot(
        &mut self,
        model_id: &str,
        source_directory: &Path,
        provenance_message: &str,
    ) -> Result<SourceSnapshotRef> {
        source_snapshot::create_source_snapshot(
            self,
            model_id,
            source_directory,
            provenance_message,
        )
    }

    fn verify_source_snapshot(
        &self,
        ref_name: &str,
        expected_snapshot_id: &RevisionId,
    ) -> Result<SourceSnapshotVerification> {
        source_snapshot::verify_source_snapshot(self, ref_name, expected_snapshot_id)
    }

    fn materialize_source_snapshot(
        &self,
        ref_name: &str,
        expected_snapshot_id: &RevisionId,
        destination: &Path,
    ) -> Result<MaterializedRevision> {
        source_snapshot::materialize_source_snapshot(
            self,
            ref_name,
            expected_snapshot_id,
            destination,
        )
    }

    fn prepare_branch_merge_candidate(
        &self,
        source_branch: &BranchName,
        resolutions: Option<&BTreeMap<PathBuf, MergeConflictChoice>>,
        destination: &Path,
    ) -> Result<BranchMergeCandidate> {
        merge::prepare_branch_merge_candidate(self, source_branch, resolutions, destination)
    }

    fn publish_branch_merge(
        &mut self,
        request: PublishBranchMergeRequest,
    ) -> Result<PublishBranchMergeResult> {
        merge::publish_branch_merge(self, request)
    }
}

pub(crate) fn ensure_destination_is_empty(destination: &Path) -> Result<()> {
    if !destination.exists() {
        return Ok(());
    }

    let mut entries = fs::read_dir(destination)?;
    if entries.next().transpose()?.is_some() {
        return Err(Error::DestinationNotEmpty(destination.to_path_buf()));
    }
    Ok(())
}

pub(crate) fn materialize_tree(
    tree: &gix::Tree<'_>,
    destination: &Path,
    relative: &Path,
    file_count: &mut usize,
) -> Result<()> {
    for entry in tree.iter() {
        let entry = entry.map_err(Error::git)?;
        let filename = entry.filename().to_owned();
        let filename = std::str::from_utf8(filename.as_ref())
            .map_err(|_| Error::InvalidPath(relative.join("<non-utf8>")))?;
        let relative_path = relative.join(filename);
        let _ = index::normalize_relative_path(&relative_path)?;

        match entry.kind() {
            EntryKind::Tree => {
                let child_destination = destination.join(&relative_path);
                fs::create_dir_all(&child_destination)?;
                let child_tree = entry.object().map_err(Error::git)?.into_tree();
                materialize_tree(&child_tree, destination, &relative_path, file_count)?;
            }
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
                let file_destination = destination.join(&relative_path);
                if let Some(parent) = file_destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                let blob = entry.object().map_err(Error::git)?.into_blob();
                fs::write(file_destination, blob.data.clone())?;
                *file_count += 1;
            }
            EntryKind::Commit => {
                return Err(Error::UnsupportedEntry {
                    path: relative_path,
                    kind: "submodule".to_owned(),
                });
            }
        }
    }
    Ok(())
}
