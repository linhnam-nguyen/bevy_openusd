use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use project_support::create_layered_test_repository;
use project_support::run_git;
use usd_git::BranchMergeCandidate;
use usd_git::BranchName;
use usd_git::Error;
use usd_git::GitRepository;
use usd_git::MergeConflictChoice;
use usd_git::MergeConflictKind;
use usd_git::PublishBranchMergeRequest;
use usd_git::Repository;
use usd_git::RevisionId;

fn collect_object_files(git_objects_dir: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    collect_files_recursive(git_objects_dir, git_objects_dir, &mut files);
    files
}

fn collect_files_recursive(root: &Path, current: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(root, &path, out);
        } else if let Ok(relative) = path.strip_prefix(root) {
            out.insert(relative.to_path_buf());
        }
    }
}

#[test]
fn fast_forward_merge_updates_branch_worktree_and_index_cleanly() {
    let repo_dir = create_layered_test_repository();
    run_git(repo_dir.path(), &["checkout", "-b", "feature/ff"]);
    fs::write(
        repo_dir.path().join("model.usda"),
        b"#usda 1.0\n(def \"fast-forward\") {}\n",
    )
    .unwrap();
    fs::write(repo_dir.path().join("added.usda"), b"#usda 1.0\n").unwrap();
    fs::remove_file(repo_dir.path().join("layers/referenced.usda")).unwrap();
    run_git(repo_dir.path(), &["add", "-A"]);
    run_git(repo_dir.path(), &["commit", "-m", "feature fast-forward"]);
    run_git(repo_dir.path(), &["checkout", "main"]);

    let mut repository = Repository::open(repo_dir.path()).expect("open repository");
    let source_branch = BranchName::new("feature/ff").unwrap();

    let ff_staging = tempfile::tempdir().expect("create ff staging dir");
    let BranchMergeCandidate::Materialized(plan) = repository
        .prepare_branch_merge_candidate(&source_branch, None, ff_staging.path())
        .expect("prepare fast-forward merge")
    else {
        panic!("expected fast-forward merge to materialize cleanly");
    };
    assert_eq!(plan.target_branch, "main");
    assert_eq!(plan.source_branch, "feature/ff");
    assert!(!plan.up_to_date);
    assert!(plan.fast_forward);
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.merge_base.as_ref(), Some(&plan.target_head));
    assert_eq!(
        plan.changed_paths,
        vec![
            PathBuf::from("added.usda"),
            PathBuf::from("layers/referenced.usda"),
            PathBuf::from("model.usda"),
        ]
    );
    assert!(ff_staging.path().join("added.usda").is_file());
    assert!(!ff_staging.path().join("layers/referenced.usda").exists());

    let published = repository
        .publish_branch_merge(PublishBranchMergeRequest {
            source_branch: source_branch.clone(),
            expected_target_branch: plan.target_branch.clone(),
            expected_target_head: plan.target_head.clone(),
            expected_source_head: plan.source_head.clone(),
            expected_index_fingerprint: plan.index_fingerprint.clone(),
            validated_source_directory: None,
            message: String::new(),
        })
        .expect("publish fast-forward merge");
    assert!(published.fast_forward);
    assert!(!published.up_to_date);
    assert_eq!(published.revision, plan.source_head);

    assert_eq!(repository.head().unwrap().unwrap().id(), &plan.source_head);
    assert_eq!(
        repository.current_branch().unwrap().as_deref(),
        Some("main")
    );
    assert!(!repository.is_dirty().expect("clean worktree after ff"));
    assert_eq!(
        fs::read(repo_dir.path().join("model.usda")).unwrap(),
        b"#usda 1.0\n(def \"fast-forward\") {}\n"
    );
    assert!(repo_dir.path().join("added.usda").is_file());
    assert!(!repo_dir.path().join("layers/referenced.usda").exists());

    let up_to_date_staging = tempfile::tempdir().expect("create up-to-date staging dir");
    let BranchMergeCandidate::UpToDate(up_to_date_plan) = repository
        .prepare_branch_merge_candidate(&source_branch, None, up_to_date_staging.path())
        .expect("prepare up-to-date merge")
    else {
        panic!("expected up-to-date outcome");
    };
    assert!(up_to_date_plan.up_to_date);
    assert!(!up_to_date_plan.fast_forward);
    assert!(up_to_date_plan.changed_paths.is_empty());
    assert!(
        fs::read_dir(up_to_date_staging.path())
            .unwrap()
            .next()
            .is_none(),
        "UpToDate must not materialize files into destination"
    );

    let noop = repository
        .publish_branch_merge(PublishBranchMergeRequest {
            source_branch,
            expected_target_branch: up_to_date_plan.target_branch,
            expected_target_head: up_to_date_plan.target_head.clone(),
            expected_source_head: up_to_date_plan.source_head,
            expected_index_fingerprint: up_to_date_plan.index_fingerprint,
            validated_source_directory: None,
            message: String::new(),
        })
        .expect("publish up-to-date noop");
    assert!(noop.up_to_date);
    assert!(!noop.fast_forward);
    assert_eq!(noop.revision, up_to_date_plan.target_head);
}

#[test]
fn clean_three_way_merge_creates_two_parent_commit_and_updates_worktree_and_index() {
    let repo_dir = create_layered_test_repository();

    run_git(repo_dir.path(), &["checkout", "-b", "feature/disjoint"]);
    fs::write(
        repo_dir.path().join("feature.usda"),
        b"#usda 1.0\n(def \"feature\") {}\n",
    )
    .unwrap();
    run_git(repo_dir.path(), &["add", "feature.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "add feature layer"]);

    run_git(repo_dir.path(), &["checkout", "main"]);
    fs::write(
        repo_dir.path().join("main_only.usda"),
        b"#usda 1.0\n(def \"main\") {}\n",
    )
    .unwrap();
    run_git(repo_dir.path(), &["add", "main_only.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "add main layer"]);

    let mut repository = Repository::open(repo_dir.path()).expect("open repository");
    let source_branch = BranchName::new("feature/disjoint").unwrap();
    let objects_before = collect_object_files(&repo_dir.path().join(".git/objects"));

    let candidate_dir = tempfile::tempdir().expect("create candidate dir");
    let BranchMergeCandidate::Materialized(plan) = repository
        .prepare_branch_merge_candidate(&source_branch, None, candidate_dir.path())
        .expect("prepare clean 3-way merge")
    else {
        panic!("expected clean 3-way merge to materialize");
    };
    assert!(!plan.up_to_date);
    assert!(!plan.fast_forward);
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.changed_paths, vec![PathBuf::from("feature.usda")]);
    assert!(candidate_dir.path().join("main_only.usda").is_file());
    assert!(candidate_dir.path().join("feature.usda").is_file());
    assert_eq!(
        collect_object_files(&repo_dir.path().join(".git/objects")),
        objects_before,
        "single-pass merge planning and materialization must not write loose objects to disk"
    );

    let published = repository
        .publish_branch_merge(PublishBranchMergeRequest {
            source_branch,
            expected_target_branch: plan.target_branch.clone(),
            expected_target_head: plan.target_head.clone(),
            expected_source_head: plan.source_head.clone(),
            expected_index_fingerprint: plan.index_fingerprint.clone(),
            validated_source_directory: Some(candidate_dir.path().to_path_buf()),
            message: "merge feature/disjoint into main".to_owned(),
        })
        .expect("publish 3-way merge commit");
    assert!(!published.fast_forward);
    assert!(!published.up_to_date);
    assert_eq!(published.changed_paths, vec![PathBuf::from("feature.usda")]);

    let commit = repository
        .read_commit(&published.revision)
        .expect("read published merge commit");
    assert_eq!(commit.parents, vec![plan.target_head, plan.source_head]);
    assert_eq!(commit.message, "merge feature/disjoint into main\n");
    assert!(!repository.is_dirty().expect("clean worktree after merge"));
    assert!(repo_dir.path().join("main_only.usda").is_file());
    assert!(repo_dir.path().join("feature.usda").is_file());
}

#[test]
fn conflicting_content_add_add_and_delete_modify_resolve_explicitly_and_publish() {
    let repo_dir = create_layered_test_repository();
    fs::write(repo_dir.path().join("shared.usda"), b"base-line\n").unwrap();
    fs::write(repo_dir.path().join("delete_mod.usda"), b"orig-delmod\n").unwrap();
    run_git(repo_dir.path(), &["add", "shared.usda", "delete_mod.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "base conflict fixtures"]);

    run_git(repo_dir.path(), &["checkout", "-b", "feature/conflicts"]);
    fs::write(repo_dir.path().join("shared.usda"), b"theirs-line\n").unwrap();
    fs::write(repo_dir.path().join("both_added.usda"), b"theirs-added\n").unwrap();
    fs::remove_file(repo_dir.path().join("delete_mod.usda")).unwrap();
    fs::write(repo_dir.path().join("clean_theirs.usda"), b"theirs-clean\n").unwrap();
    run_git(repo_dir.path(), &["add", "-A"]);
    run_git(
        repo_dir.path(),
        &["commit", "-m", "feature conflicting edits"],
    );

    run_git(repo_dir.path(), &["checkout", "main"]);
    fs::write(repo_dir.path().join("shared.usda"), b"ours-line\n").unwrap();
    fs::write(repo_dir.path().join("both_added.usda"), b"ours-added\n").unwrap();
    fs::write(repo_dir.path().join("delete_mod.usda"), b"ours-modified\n").unwrap();
    run_git(repo_dir.path(), &["add", "-A"]);
    run_git(repo_dir.path(), &["commit", "-m", "main conflicting edits"]);

    let mut repository = Repository::open(repo_dir.path()).expect("open repository");
    let source_branch = BranchName::new("feature/conflicts").unwrap();
    let head_before = repository.head().unwrap();
    let index_before = repository.index_snapshot().unwrap();
    let objects_before = collect_object_files(&repo_dir.path().join(".git/objects"));

    let preview_dir = tempfile::tempdir().expect("create preview dir");
    let BranchMergeCandidate::UnresolvedConflicts(plan) = repository
        .prepare_branch_merge_candidate(&source_branch, None, preview_dir.path())
        .expect("prepare conflicting merge preview")
    else {
        panic!("expected unresolved conflicts");
    };
    assert!(!plan.up_to_date);
    assert!(!plan.fast_forward);
    assert_eq!(plan.conflicts.len(), 3);
    assert!(
        fs::read_dir(preview_dir.path()).unwrap().next().is_none(),
        "unresolved preview must not materialize into destination"
    );

    let by_path = plan
        .conflicts
        .iter()
        .map(|conflict| (conflict.path.clone(), conflict))
        .collect::<BTreeMap<_, _>>();

    let content_conflict = by_path
        .get(&PathBuf::from("shared.usda"))
        .expect("content conflict reported");
    assert_eq!(content_conflict.kind, MergeConflictKind::Content);
    assert_eq!(
        content_conflict.base_blob.as_deref(),
        Some(&b"base-line\n"[..])
    );
    assert_eq!(
        content_conflict.ours_blob.as_deref(),
        Some(&b"ours-line\n"[..])
    );
    assert_eq!(
        content_conflict.theirs_blob.as_deref(),
        Some(&b"theirs-line\n"[..])
    );

    let add_add_conflict = by_path
        .get(&PathBuf::from("both_added.usda"))
        .expect("add/add conflict reported");
    assert_eq!(add_add_conflict.kind, MergeConflictKind::AddAdd);
    assert_eq!(add_add_conflict.base_blob, None);
    assert_eq!(
        add_add_conflict.ours_blob.as_deref(),
        Some(&b"ours-added\n"[..])
    );
    assert_eq!(
        add_add_conflict.theirs_blob.as_deref(),
        Some(&b"theirs-added\n"[..])
    );

    let del_mod_conflict = by_path
        .get(&PathBuf::from("delete_mod.usda"))
        .expect("delete/modify conflict reported");
    assert_eq!(del_mod_conflict.kind, MergeConflictKind::DeleteModify);
    assert_eq!(
        del_mod_conflict.base_blob.as_deref(),
        Some(&b"orig-delmod\n"[..])
    );
    assert_eq!(
        del_mod_conflict.ours_blob.as_deref(),
        Some(&b"ours-modified\n"[..])
    );
    assert_eq!(del_mod_conflict.theirs_blob, None);

    assert_eq!(repository.head().unwrap(), head_before);
    assert_eq!(repository.index_snapshot().unwrap(), index_before);
    assert_eq!(
        collect_object_files(&repo_dir.path().join(".git/objects")),
        objects_before
    );
    assert!(!repository.is_dirty().unwrap());

    // Partial resolutions leave destination untouched and return UnresolvedConflicts.
    let partial_dir = tempfile::tempdir().expect("create partial-res dir");
    let mut partial = BTreeMap::new();
    partial.insert(PathBuf::from("shared.usda"), MergeConflictChoice::KeepOurs);
    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &source_branch,
            Some(&partial),
            partial_dir.path(),
        ),
        Ok(BranchMergeCandidate::UnresolvedConflicts(p)) if p.conflicts.len() == 3
    ));
    assert!(fs::read_dir(partial_dir.path()).unwrap().next().is_none());

    // Extra unknown resolution path also fails closed with UnresolvedConflicts.
    let mut with_unknown = BTreeMap::new();
    with_unknown.insert(
        PathBuf::from("shared.usda"),
        MergeConflictChoice::AcceptTheirs,
    );
    with_unknown.insert(
        PathBuf::from("both_added.usda"),
        MergeConflictChoice::KeepOurs,
    );
    with_unknown.insert(
        PathBuf::from("delete_mod.usda"),
        MergeConflictChoice::AcceptTheirs,
    );
    with_unknown.insert(
        PathBuf::from("nonexistent.usda"),
        MergeConflictChoice::KeepOurs,
    );
    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &source_branch,
            Some(&with_unknown),
            partial_dir.path(),
        ),
        Ok(BranchMergeCandidate::UnresolvedConflicts(_))
    ));
    assert!(fs::read_dir(partial_dir.path()).unwrap().next().is_none());

    let mut resolutions = BTreeMap::new();
    resolutions.insert(
        PathBuf::from("shared.usda"),
        MergeConflictChoice::AcceptTheirs,
    );
    resolutions.insert(
        PathBuf::from("both_added.usda"),
        MergeConflictChoice::KeepOurs,
    );
    resolutions.insert(
        PathBuf::from("delete_mod.usda"),
        MergeConflictChoice::AcceptTheirs,
    );

    let resolved_dir = tempfile::tempdir().expect("create resolved candidate dir");
    let BranchMergeCandidate::Materialized(resolved_plan) = repository
        .prepare_branch_merge_candidate(&source_branch, Some(&resolutions), resolved_dir.path())
        .expect("materialize resolved candidate")
    else {
        panic!("expected resolved candidate to materialize");
    };
    assert_eq!(resolved_plan.conflicts.len(), 3);
    assert_eq!(
        fs::read(resolved_dir.path().join("shared.usda")).unwrap(),
        b"theirs-line\n"
    );
    assert_eq!(
        fs::read(resolved_dir.path().join("both_added.usda")).unwrap(),
        b"ours-added\n"
    );
    assert!(!resolved_dir.path().join("delete_mod.usda").exists());
    assert_eq!(
        fs::read(resolved_dir.path().join("clean_theirs.usda")).unwrap(),
        b"theirs-clean\n"
    );
    assert_eq!(
        resolved_plan.changed_paths,
        vec![
            PathBuf::from("clean_theirs.usda"),
            PathBuf::from("delete_mod.usda"),
            PathBuf::from("shared.usda"),
        ]
    );
    assert_eq!(
        collect_object_files(&repo_dir.path().join(".git/objects")),
        objects_before
    );

    let published = repository
        .publish_branch_merge(PublishBranchMergeRequest {
            source_branch,
            expected_target_branch: plan.target_branch.clone(),
            expected_target_head: plan.target_head.clone(),
            expected_source_head: plan.source_head.clone(),
            expected_index_fingerprint: plan.index_fingerprint.clone(),
            validated_source_directory: Some(resolved_dir.path().to_path_buf()),
            message: "resolve conflicts and merge feature/conflicts".to_owned(),
        })
        .expect("publish resolved merge commit");
    let merge_commit = repository
        .read_commit(&published.revision)
        .expect("read merge commit");
    assert_eq!(
        merge_commit.parents,
        vec![plan.target_head, plan.source_head]
    );
    assert!(!repository.is_dirty().unwrap());
    assert_eq!(
        fs::read(repo_dir.path().join("shared.usda")).unwrap(),
        b"theirs-line\n"
    );
    assert_eq!(
        fs::read(repo_dir.path().join("both_added.usda")).unwrap(),
        b"ours-added\n"
    );
    assert!(!repo_dir.path().join("delete_mod.usda").exists());
    assert_eq!(
        fs::read(repo_dir.path().join("clean_theirs.usda")).unwrap(),
        b"theirs-clean\n"
    );
}

#[test]
fn merge_rejects_dirty_conflicted_detached_unborn_self_unrelated_and_concurrent_drift() {
    let scratch_dest = tempfile::tempdir().expect("create scratch destination");

    let unborn_dir = tempfile::tempdir().expect("create unborn dir");
    let unborn_repo = Repository::init(unborn_dir.path()).expect("init unborn repo");
    assert!(matches!(
        unborn_repo.prepare_branch_merge_candidate(
            &BranchName::new("other").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::UnbornHead)
    ));

    let repo_dir = create_layered_test_repository();
    run_git(repo_dir.path(), &["branch", "feature/peer"]);
    let mut repository = Repository::open(repo_dir.path()).expect("open repository");

    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &BranchName::new("main").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::CannotMergeCurrentBranch(name)) if name == "main"
    ));
    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &BranchName::new("missing").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::BranchNotFound(name)) if name == "missing"
    ));

    fs::write(repo_dir.path().join("untracked.usda"), b"dirty\n").unwrap();
    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &BranchName::new("feature/peer").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::DirtyWorkingTree)
    ));
    fs::remove_file(repo_dir.path().join("untracked.usda")).unwrap();

    // Unrelated histories via an orphan branch.
    run_git(repo_dir.path(), &["checkout", "--orphan", "orphan/root"]);
    run_git(repo_dir.path(), &["rm", "-rf", "."]);
    fs::write(repo_dir.path().join("orphan.usda"), b"#usda 1.0\n").unwrap();
    run_git(repo_dir.path(), &["add", "orphan.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "unrelated root"]);
    run_git(repo_dir.path(), &["checkout", "main"]);
    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &BranchName::new("orphan/root").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::UnrelatedHistories)
    ));

    // Concurrent HEAD drift during publish fails closed.
    run_git(repo_dir.path(), &["checkout", "feature/peer"]);
    fs::write(repo_dir.path().join("peer.usda"), b"#usda 1.0\n").unwrap();
    run_git(repo_dir.path(), &["add", "peer.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "peer change"]);
    run_git(repo_dir.path(), &["checkout", "main"]);

    let peer_dest = tempfile::tempdir().expect("create peer staging dir");
    let BranchMergeCandidate::Materialized(plan) = repository
        .prepare_branch_merge_candidate(
            &BranchName::new("feature/peer").unwrap(),
            None,
            peer_dest.path(),
        )
        .expect("prepare peer ff merge")
    else {
        panic!("expected fast-forward materialization");
    };
    let head_before = repository.head().unwrap().unwrap();
    assert!(matches!(
        repository.publish_branch_merge(PublishBranchMergeRequest {
            source_branch: BranchName::new("feature/peer").unwrap(),
            expected_target_branch: plan.target_branch.clone(),
            expected_target_head: RevisionId::new("0".repeat(40)),
            expected_source_head: plan.source_head.clone(),
            expected_index_fingerprint: plan.index_fingerprint.clone(),
            validated_source_directory: None,
            message: String::new(),
        }),
        Err(Error::ConcurrentChange(_))
    ));
    assert_eq!(repository.head().unwrap().unwrap(), head_before);

    // Detached HEAD rejection.
    run_git(repo_dir.path(), &["checkout", "--detach", "HEAD"]);
    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &BranchName::new("feature/peer").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::DetachedHead)
    ));
    run_git(repo_dir.path(), &["checkout", "main"]);

    // Conflicted index rejection.
    run_git(repo_dir.path(), &["checkout", "-b", "feature/idx-conflict"]);
    fs::write(repo_dir.path().join("model.usda"), b"side-b\n").unwrap();
    run_git(repo_dir.path(), &["add", "model.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "side b"]);
    run_git(repo_dir.path(), &["checkout", "main"]);
    fs::write(repo_dir.path().join("model.usda"), b"side-a\n").unwrap();
    run_git(repo_dir.path(), &["add", "model.usda"]);
    run_git(repo_dir.path(), &["commit", "-m", "side a"]);

    let git_merge = Command::new("git")
        .args(["merge", "feature/idx-conflict"])
        .current_dir(repo_dir.path())
        .output()
        .expect("run git merge to seed conflicted index");
    assert!(!git_merge.status.success());

    assert!(matches!(
        repository.prepare_branch_merge_candidate(
            &BranchName::new("feature/peer").unwrap(),
            None,
            scratch_dest.path(),
        ),
        Err(Error::ConflictedIndex(paths)) if paths == vec![PathBuf::from("model.usda")]
    ));
}
