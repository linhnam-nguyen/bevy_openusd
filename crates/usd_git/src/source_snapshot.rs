use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use gix::bstr::ByteSlice;
use gix::object::tree::EntryKind;
use gix::objs::Commit;
use gix::refs::FullName;
use gix::refs::Target;
use gix::refs::file::transaction::prepare::MustNotExist;
use gix::refs::transaction::Change;
use gix::refs::transaction::LogChange;
use gix::refs::transaction::PreviousValue;
use gix::refs::transaction::RefEdit;
use gix::refs::transaction::RefLog;

use crate::Error;
use crate::MaterializedRevision;
use crate::Repository;
use crate::Result;
use crate::RevisionId;
use crate::commit;
use crate::index;
use crate::repository;

/// Git reference namespace prefix for immutable protected source snapshots.
pub const SOURCE_SNAPSHOT_REF_PREFIX: &str = "refs/nemeton/sources/";

/// Git fetch refspec that replicates protected source snapshots across clones and fetches.
pub const SOURCE_SNAPSHOT_REFSPEC: &str = "+refs/nemeton/sources/*:refs/nemeton/sources/*";

/// Identifier and Git reference metadata for a protected immutable source snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceSnapshotRef {
    pub model_id: String,
    pub snapshot_id: RevisionId,
    pub ref_name: String,
}

/// Verification summary for a protected immutable source snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceSnapshotVerification {
    pub ref_name: String,
    pub snapshot_id: RevisionId,
    pub tree_id: RevisionId,
    pub file_count: usize,
}

pub(crate) fn create_source_snapshot(
    repository: &mut Repository,
    model_id: &str,
    source_directory: &Path,
    provenance_message: &str,
) -> Result<SourceSnapshotRef> {
    validate_model_id(model_id)?;
    if !source_directory.is_dir() {
        return Err(Error::InvalidSourceDirectory(
            source_directory.to_path_buf(),
        ));
    }

    let message = commit::validate_and_normalize_message(provenance_message.to_owned())?;
    let mut written_entries = BTreeMap::new();
    let tree_id = commit::write_source_tree(
        &repository.inner,
        source_directory,
        "",
        commit::SourceTreeBlobMode::RegularBlobOnly,
        &mut written_entries,
    )?;

    let signature = source_snapshot_signature();
    let commit_object = Commit {
        tree: tree_id,
        parents: std::iter::empty().collect(),
        author: signature.clone(),
        committer: signature,
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    let commit_oid = repository
        .inner
        .write_object(&commit_object)
        .map_err(Error::git)?
        .detach();

    let snapshot_id = RevisionId::new(commit_oid.to_string());
    let ref_name = format!("{SOURCE_SNAPSHOT_REF_PREFIX}{model_id}/{snapshot_id}");
    let full_name = FullName::try_from(ref_name.as_str())
        .map_err(|_| Error::InvalidSourceSnapshotRef(ref_name.clone()))?;

    let _ = create_immutable_snapshot_ref(
        &repository.inner,
        full_name,
        commit_oid,
        "source-snapshot: create",
    )?;
    ensure_configured_remote_source_snapshot_refspecs(repository)?;

    Ok(SourceSnapshotRef {
        model_id: model_id.to_owned(),
        snapshot_id,
        ref_name,
    })
}

pub(crate) fn verify_source_snapshot(
    repository: &Repository,
    ref_name: &str,
    expected_snapshot_id: &RevisionId,
) -> Result<SourceSnapshotVerification> {
    let commit = resolve_verified_snapshot_commit(repository, ref_name, expected_snapshot_id)?;
    let tree = commit.tree().map_err(Error::git)?;
    let tree_id = RevisionId::new(tree.id().to_string());
    let mut file_count = 0usize;
    verify_tree_objects(&tree, Path::new(""), &mut file_count)?;

    Ok(SourceSnapshotVerification {
        ref_name: ref_name.to_owned(),
        snapshot_id: expected_snapshot_id.clone(),
        tree_id,
        file_count,
    })
}

pub(crate) fn materialize_source_snapshot(
    repository: &Repository,
    ref_name: &str,
    expected_snapshot_id: &RevisionId,
    destination: &Path,
) -> Result<MaterializedRevision> {
    let commit = resolve_verified_snapshot_commit(repository, ref_name, expected_snapshot_id)?;
    let tree = commit.tree().map_err(Error::git)?;
    repository::ensure_destination_is_empty(destination)?;
    fs::create_dir_all(destination)?;

    let mut file_count = 0usize;
    repository::materialize_tree(&tree, destination, Path::new(""), &mut file_count)?;

    Ok(MaterializedRevision {
        revision: expected_snapshot_id.clone(),
        root: destination.to_path_buf(),
        file_count,
    })
}

fn resolve_verified_snapshot_commit<'repo>(
    repository: &'repo Repository,
    ref_name: &str,
    expected_snapshot_id: &RevisionId,
) -> Result<gix::Commit<'repo>> {
    let (full_name, _, snapshot_hex) = validate_snapshot_ref_name(ref_name)?;
    let Some(mut reference) = repository
        .inner
        .try_find_reference(&full_name)
        .map_err(Error::git)?
    else {
        return Err(Error::SourceSnapshotNotFound(ref_name.to_owned()));
    };

    if snapshot_hex != expected_snapshot_id.as_str() {
        return Err(Error::SourceSnapshotMismatch {
            expected: expected_snapshot_id.clone(),
            actual: RevisionId::new(snapshot_hex),
        });
    }

    let commit = reference.peel_to_commit().map_err(Error::git)?;
    let actual_id = RevisionId::new(commit.id().to_string());
    if &actual_id != expected_snapshot_id {
        return Err(Error::SourceSnapshotMismatch {
            expected: expected_snapshot_id.clone(),
            actual: actual_id,
        });
    }

    Ok(commit)
}

fn ensure_configured_remote_source_snapshot_refspecs(repository: &Repository) -> Result<()> {
    let config_path = repository
        .inner
        .config_path(gix::config::Source::Local)
        .map_err(Error::git)?;
    let mut tx = repository
        .inner
        .config_file_mut(config_path)
        .map_err(Error::git)?;

    let remote_names: Vec<gix::bstr::BString> = tx
        .sections_by_name("remote")
        .map(|sections| {
            let mut names = BTreeSet::new();
            for section in sections {
                if let Some(subsection) = section.header().subsection_name()
                    && !subsection.is_empty()
                {
                    names.insert(subsection.to_owned());
                }
            }
            names.into_iter().collect()
        })
        .unwrap_or_default();

    if remote_names.is_empty() {
        return Ok(());
    }

    let mut modified = false;
    for remote_name in remote_names {
        let subsection = Some(remote_name.as_bstr());
        let already_configured =
            tx.strings_by("remote", subsection, "fetch")
                .is_some_and(|values| {
                    values.iter().any(|value| {
                        value.as_bstr() == SOURCE_SNAPSHOT_REFSPEC.as_bytes().as_bstr()
                    })
                });
        if already_configured {
            continue;
        }

        let mut section = tx.section_mut("remote", subsection).map_err(Error::git)?;
        section
            .push("fetch", Some(SOURCE_SNAPSHOT_REFSPEC.as_bytes().as_bstr()))
            .map_err(Error::git)?;
        modified = true;
    }

    if modified {
        tx.commit().map_err(Error::git)?;
    }
    Ok(())
}

fn source_snapshot_signature() -> gix::actor::Signature {
    gix::actor::Signature {
        name: "Nemeton Source Baseline".into(),
        email: "nemeton@local".into(),
        time: gix::date::Time {
            seconds: 0,
            offset: 0,
        },
    }
}

fn validate_model_id(model_id: &str) -> Result<()> {
    let invalid = model_id.is_empty()
        || model_id == "."
        || model_id == ".."
        || model_id.starts_with('.')
        || model_id.ends_with('.')
        || model_id.ends_with(".lock")
        || model_id.contains("..")
        || model_id.contains("@{")
        || model_id.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, '/' | '\\' | '~' | '^' | ':' | '?' | '*' | '[')
        });
    if invalid {
        return Err(Error::InvalidSourceSnapshotRef(model_id.to_owned()));
    }

    let probe = format!("{SOURCE_SNAPSHOT_REF_PREFIX}{model_id}/probe");
    FullName::try_from(probe.as_str())
        .map_err(|_| Error::InvalidSourceSnapshotRef(model_id.to_owned()))?;
    Ok(())
}

fn validate_snapshot_ref_name(ref_name: &str) -> Result<(FullName, String, String)> {
    let Some(suffix) = ref_name.strip_prefix(SOURCE_SNAPSHOT_REF_PREFIX) else {
        return Err(Error::InvalidSourceSnapshotRef(ref_name.to_owned()));
    };
    let Some((model_id, snapshot_hex)) = suffix.split_once('/') else {
        return Err(Error::InvalidSourceSnapshotRef(ref_name.to_owned()));
    };
    if snapshot_hex.is_empty() || snapshot_hex.contains('/') {
        return Err(Error::InvalidSourceSnapshotRef(ref_name.to_owned()));
    }
    validate_model_id(model_id)?;
    let _ = gix::ObjectId::from_hex(snapshot_hex.as_bytes())
        .map_err(|_| Error::InvalidSourceSnapshotRef(ref_name.to_owned()))?;
    let full_name = FullName::try_from(ref_name)
        .map_err(|_| Error::InvalidSourceSnapshotRef(ref_name.to_owned()))?;
    Ok((full_name, model_id.to_owned(), snapshot_hex.to_owned()))
}

/// Create an immutable snapshot ref pointing to `commit_oid`.
///
/// Returns `Ok(true)` when the ref was newly created, `Ok(false)` when it
/// already existed with the exact same `commit_oid`, or `Err(SourceSnapshotMismatch)`
/// when it already points to a different object.
fn create_immutable_snapshot_ref(
    repository: &gix::Repository,
    full_name: FullName,
    commit_oid: gix::ObjectId,
    log_message: &str,
) -> Result<bool> {
    if let Some(mut existing) = repository
        .try_find_reference(&full_name)
        .map_err(Error::git)?
    {
        let existing_oid = existing.peel_to_id().map_err(Error::git)?.detach();
        if existing_oid == commit_oid {
            return Ok(false);
        }
        return Err(Error::SourceSnapshotMismatch {
            expected: RevisionId::new(commit_oid.to_string()),
            actual: RevisionId::new(existing_oid.to_string()),
        });
    }

    let signature = source_snapshot_signature();
    let mut time_buf = gix::date::parse::TimeBuf::default();
    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: log_message.into(),
            },
            expected: PreviousValue::MustNotExist,
            new: Target::Object(commit_oid),
        },
        name: full_name.clone(),
        deref: false,
    };

    match repository.edit_references_as([edit], Some(signature.to_ref(&mut time_buf))) {
        Ok(_) => Ok(true),
        Err(error) if error.downcast_any_ref::<MustNotExist>().is_some() => {
            if let Some(mut existing) = repository
                .try_find_reference(&full_name)
                .map_err(Error::git)?
            {
                let existing_oid = existing.peel_to_id().map_err(Error::git)?.detach();
                if existing_oid == commit_oid {
                    return Ok(false);
                }
                return Err(Error::SourceSnapshotMismatch {
                    expected: RevisionId::new(commit_oid.to_string()),
                    actual: RevisionId::new(existing_oid.to_string()),
                });
            }
            Err(Error::git(error))
        }
        Err(error) => Err(Error::git(error)),
    }
}

fn verify_tree_objects(
    tree: &gix::Tree<'_>,
    relative: &Path,
    file_count: &mut usize,
) -> Result<()> {
    for entry in tree.iter() {
        let entry = entry.map_err(Error::git)?;
        let filename = std::str::from_utf8(entry.filename().as_ref())
            .map_err(|_| Error::InvalidPath(relative.join("<non-utf8>")))?;
        let relative_path = relative.join(filename);
        let _ = index::normalize_relative_path(&relative_path)?;

        match entry.kind() {
            EntryKind::Tree => {
                let child_tree = entry
                    .object()
                    .map_err(Error::git)?
                    .try_into_tree()
                    .map_err(Error::git)?;
                verify_tree_objects(&child_tree, &relative_path, file_count)?;
            }
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
                let _blob = entry
                    .object()
                    .map_err(Error::git)?
                    .try_into_blob()
                    .map_err(Error::git)?;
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
