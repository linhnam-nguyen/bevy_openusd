use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use project_support::create_layered_test_repository;
use project_support::run_git;
use usd_git::BranchName;
use usd_git::CommitRequest;
use usd_git::Error;
use usd_git::GitRepository;
use usd_git::Repository;
use usd_git::ScopedCommitRequest;

fn run_git_status_output(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git command")
}

fn copy_head_to_source_dir(repository: &Repository, destination: &Path) {
    if let Some(head) = repository.head().expect("read HEAD") {
        repository
            .materialize_revision(head.id(), destination)
            .expect("materialize HEAD into source dir");
    } else {
        fs::create_dir_all(destination).expect("create empty source dir");
    }
}

fn create_conflicted_repository() -> tempfile::TempDir {
    let directory = create_layered_test_repository();
    run_git(directory.path(), &["checkout", "-b", "feature/conflict"]);
    fs::write(
        directory.path().join("model.usda"),
        b"#usda 1.0\n(def \"feature-side\") {}\n",
    )
    .unwrap();
    run_git(directory.path(), &["add", "model.usda"]);
    run_git(directory.path(), &["commit", "-m", "feature edit"]);

    run_git(directory.path(), &["checkout", "main"]);
    fs::write(
        directory.path().join("model.usda"),
        b"#usda 1.0\n(def \"main-side\") {}\n",
    )
    .unwrap();
    run_git(directory.path(), &["add", "model.usda"]);
    run_git(directory.path(), &["commit", "-m", "main edit"]);

    let merge = run_git_status_output(directory.path(), &["merge", "feature/conflict"]);
    assert!(
        !merge.status.success(),
        "expected merge to produce a real index conflict"
    );
    directory
}

#[test]
fn selective_commit_preserves_unrelated_staged_unstaged_untracked_and_executable_state() {
    let directory = create_layered_test_repository();

    // Add an executable script and an unrelated tracked file to HEAD.
    fs::create_dir_all(directory.path().join("scripts")).unwrap();
    fs::write(
        directory.path().join("scripts/build.sh"),
        b"#!/bin/sh\necho v1\n",
    )
    .unwrap();
    fs::write(directory.path().join("notes.txt"), b"notes v1\n").unwrap();
    fs::write(directory.path().join("unstaged.txt"), b"unstaged v1\n").unwrap();
    run_git(
        directory.path(),
        &["add", "scripts/build.sh", "notes.txt", "unstaged.txt"],
    );
    run_git(
        directory.path(),
        &["update-index", "--chmod=+x", "scripts/build.sh"],
    );
    run_git(
        directory.path(),
        &["commit", "-m", "add executable script and unrelated files"],
    );

    // Prepare unrelated user state in index and worktree:
    // 1. Pre-staged unrelated file (`notes.txt`)
    let staged_notes_bytes = b"notes staged by user\n";
    fs::write(directory.path().join("notes.txt"), staged_notes_bytes).unwrap();
    run_git(directory.path(), &["add", "notes.txt"]);

    // 2. Unstaged modification on another tracked file (`unstaged.txt`)
    let unstaged_edit_bytes = b"unstaged worktree edit\n";
    fs::write(directory.path().join("unstaged.txt"), unstaged_edit_bytes).unwrap();

    // 3. Untracked non-ignored file (`scratch.txt`)
    let untracked_bytes = b"untracked scratch file\n";
    fs::write(directory.path().join("scratch.txt"), untracked_bytes).unwrap();

    // 4. Live worktree edit to the scoped files we are about to commit:
    //    `model.usda` matches the committed bytes; `scripts/build.sh` differs in worktree
    //    so its worktree diff must remain truthful after commit.
    let committed_model_bytes = b"#usda 1.0\n(def \"scoped-commit\") {}\n";
    let committed_script_bytes = b"#!/bin/sh\necho v2\n";
    let worktree_script_bytes = b"#!/bin/sh\necho unsaved-worktree\n";
    fs::write(directory.path().join("model.usda"), committed_model_bytes).unwrap();
    fs::write(
        directory.path().join("scripts/build.sh"),
        worktree_script_bytes,
    )
    .unwrap();

    let mut repository = Repository::open(directory.path()).expect("open repository");
    let before_head = repository.head().unwrap().expect("HEAD exists");
    let before_branch = repository.current_branch().unwrap();
    let before_index = repository.index_snapshot().expect("snapshot index");
    assert!(!before_index.has_conflicts());

    let pre_staged_notes_entry = before_index
        .entries
        .get(Path::new("notes.txt"))
        .expect("notes.txt in index")
        .clone();
    let pre_unstaged_entry = before_index
        .entries
        .get(Path::new("unstaged.txt"))
        .expect("unstaged.txt in index")
        .clone();
    assert!(
        before_index
            .entries
            .get(Path::new("scripts/build.sh"))
            .expect("script in index")
            .executable,
        "scripts/build.sh must start executable in index"
    );

    let before_path_state = repository
        .worktree_path_state()
        .expect("inspect worktree path state");
    assert!(before_path_state.staged.contains(Path::new("notes.txt")));
    assert!(
        before_path_state
            .unstaged
            .contains(Path::new("unstaged.txt"))
    );
    assert!(before_path_state.unstaged.contains(Path::new("model.usda")));
    assert!(
        before_path_state
            .untracked
            .contains(Path::new("scratch.txt"))
    );
    assert!(before_path_state.conflicted.is_empty());

    // Build candidate source tree from HEAD + only the committed scope.
    let source_dir = tempfile::tempdir().expect("create source directory");
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::write(source_dir.path().join("model.usda"), committed_model_bytes).unwrap();
    fs::write(
        source_dir.path().join("scripts/build.sh"),
        committed_script_bytes,
    )
    .unwrap();

    let committed_paths = BTreeSet::from([
        PathBuf::from("model.usda"),
        PathBuf::from("scripts/build.sh"),
    ]);
    let result = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "scoped commit preserving unrelated state".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths,
            expected_head: Some(before_head.id().clone()),
            expected_branch: before_branch,
            expected_index_fingerprint: before_index.fingerprint.clone(),
        })
        .expect("publish scoped commit");

    assert_ne!(result.revision, *before_head.id());
    assert_eq!(
        result.changed_paths,
        vec![
            PathBuf::from("model.usda"),
            PathBuf::from("scripts/build.sh")
        ]
    );

    // Verify HEAD tree has the committed edits, executable bit preserved, and HEAD's old notes.txt.
    let head_entries = repository
        .head_tree_entries()
        .expect("read HEAD tree entries");
    assert!(
        head_entries
            .get(Path::new("scripts/build.sh"))
            .expect("script in HEAD")
            .executable,
        "scripts/build.sh executable mode must be preserved in HEAD tree"
    );
    let materialized = tempfile::tempdir().expect("create materialized dir");
    repository
        .materialize_revision(&result.revision, materialized.path())
        .expect("materialize committed revision");
    assert_eq!(
        fs::read(materialized.path().join("model.usda")).unwrap(),
        committed_model_bytes
    );
    assert_eq!(
        fs::read(materialized.path().join("scripts/build.sh")).unwrap(),
        committed_script_bytes
    );
    assert_eq!(
        fs::read(materialized.path().join("notes.txt")).unwrap(),
        b"notes v1\n",
        "unrelated pre-staged notes.txt must not leak into HEAD tree"
    );

    // Verify `.git/index` kept unrelated entries 100% intact and updated only committed paths.
    let after_index = repository.index_snapshot().expect("snapshot index after");
    assert_eq!(
        after_index.entries.get(Path::new("notes.txt")),
        Some(&pre_staged_notes_entry),
        "pre-staged notes.txt index entry must remain intact"
    );
    assert_eq!(
        after_index.entries.get(Path::new("unstaged.txt")),
        Some(&pre_unstaged_entry),
        "unrelated unstaged.txt index entry must remain intact"
    );
    assert_eq!(
        after_index
            .entries
            .get(Path::new("model.usda"))
            .unwrap()
            .object_id,
        head_entries.get(Path::new("model.usda")).unwrap().object_id
    );
    let after_script_index = after_index
        .entries
        .get(Path::new("scripts/build.sh"))
        .expect("script in index after commit");
    assert_eq!(
        after_script_index.object_id,
        head_entries
            .get(Path::new("scripts/build.sh"))
            .unwrap()
            .object_id
    );
    assert!(
        after_script_index.executable,
        "scripts/build.sh executable mode must be preserved in index"
    );

    // Verify worktree bytes are untouched and worktree_path_state is completely truthful.
    assert_eq!(
        fs::read(directory.path().join("notes.txt")).unwrap(),
        staged_notes_bytes
    );
    assert_eq!(
        fs::read(directory.path().join("unstaged.txt")).unwrap(),
        unstaged_edit_bytes
    );
    assert_eq!(
        fs::read(directory.path().join("scratch.txt")).unwrap(),
        untracked_bytes
    );
    assert_eq!(
        fs::read(directory.path().join("scripts/build.sh")).unwrap(),
        worktree_script_bytes
    );

    let after_path_state = repository
        .worktree_path_state()
        .expect("inspect worktree path state after commit");
    assert!(
        after_path_state.staged.contains(Path::new("notes.txt")),
        "unrelated staged file must remain staged"
    );
    assert!(
        !after_path_state.staged.contains(Path::new("model.usda")),
        "committed model.usda must not appear staged"
    );
    assert!(
        !after_path_state.unstaged.contains(Path::new("model.usda")),
        "committed model.usda matching worktree must appear clean"
    );
    assert!(
        after_path_state
            .unstaged
            .contains(Path::new("scripts/build.sh")),
        "committed script differing from worktree must remain unstaged"
    );
    assert!(
        after_path_state
            .unstaged
            .contains(Path::new("unstaged.txt")),
        "unrelated unstaged file must remain unstaged"
    );
    assert!(
        after_path_state
            .untracked
            .contains(Path::new("scratch.txt")),
        "unrelated untracked file must remain untracked"
    );
}

#[test]
fn unborn_head_initial_scoped_commit_succeeds_and_preserves_pre_staged_entries() {
    let directory = tempfile::tempdir().expect("create unborn repository dir");
    run_git(directory.path(), &["init", "-b", "main"]);
    run_git(directory.path(), &["config", "user.name", "USDHub Test"]);
    run_git(
        directory.path(),
        &["config", "user.email", "test@usdhub.invalid"],
    );

    fs::write(directory.path().join("pre_staged.txt"), b"keep staged\n").unwrap();
    run_git(directory.path(), &["add", "pre_staged.txt"]);
    fs::write(directory.path().join("model.usda"), b"#usda 1.0\n").unwrap();

    let mut repository = Repository::open(directory.path()).expect("open unborn repository");
    assert!(repository.head().unwrap().is_none());
    assert!(repository.head_tree_entries().unwrap().is_empty());
    let before_index = repository.index_snapshot().expect("snapshot unborn index");
    let pre_staged_entry = before_index
        .entries
        .get(Path::new("pre_staged.txt"))
        .expect("pre_staged.txt in index")
        .clone();

    let source_dir = tempfile::tempdir().expect("create source directory");
    fs::write(source_dir.path().join("model.usda"), b"#usda 1.0\n").unwrap();

    let result = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "initial scoped commit".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: None,
            expected_branch: Some("main".to_owned()),
            expected_index_fingerprint: before_index.fingerprint,
        })
        .expect("publish initial scoped commit");

    let head = repository.head().unwrap().expect("HEAD now exists");
    assert_eq!(head.id(), &result.revision);
    assert_eq!(result.changed_paths, vec![PathBuf::from("model.usda")]);

    let commit_info = repository.read_commit(&result.revision).unwrap();
    assert!(commit_info.parents.is_empty());
    assert_eq!(commit_info.message, "initial scoped commit\n");

    let after_index = repository.index_snapshot().unwrap();
    assert_eq!(
        after_index.entries.get(Path::new("pre_staged.txt")),
        Some(&pre_staged_entry),
        "pre-staged unrelated entry must survive unborn initial scoped commit"
    );
    assert!(after_index.entries.contains_key(Path::new("model.usda")));
}

#[test]
fn conflicted_index_is_rejected_by_scoped_and_whole_tree_commits_without_mutation() {
    let directory = create_conflicted_repository();
    let mut repository = Repository::open(directory.path()).expect("open conflicted repo");

    let before_head = repository.head().unwrap().expect("HEAD exists");
    let before_branch = repository.current_branch().unwrap();
    let before_index = repository.index_snapshot().expect("snapshot index");
    assert!(before_index.has_conflicts());
    assert_eq!(
        before_index.conflicted_paths,
        vec![PathBuf::from("model.usda")]
    );

    let path_state = repository
        .worktree_path_state()
        .expect("read conflicted worktree path state");
    assert!(path_state.conflicted.contains(Path::new("model.usda")));

    let source_dir = tempfile::tempdir().expect("create source dir");
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::write(
        source_dir.path().join("model.usda"),
        b"#usda 1.0\n(def \"attempt\") {}\n",
    )
    .unwrap();

    let scoped_err = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "must reject conflict".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: Some(before_head.id().clone()),
            expected_branch: before_branch,
            expected_index_fingerprint: before_index.fingerprint.clone(),
        })
        .expect_err("scoped commit must reject conflicted index");
    assert!(matches!(
        scoped_err,
        Error::ConflictedIndex(paths) if paths == vec![PathBuf::from("model.usda")]
    ));

    let whole_err = repository
        .create_commit(CommitRequest::new(
            "must reject conflict",
            source_dir.path(),
        ))
        .expect_err("whole-tree commit must reject conflicted index");
    assert!(matches!(
        whole_err,
        Error::ConflictedIndex(paths) if paths == vec![PathBuf::from("model.usda")]
    ));

    assert_eq!(repository.head().unwrap().unwrap(), before_head);
    assert_eq!(
        repository.index_snapshot().unwrap().fingerprint,
        before_index.fingerprint
    );
}

#[test]
fn concurrent_head_branch_and_index_drift_are_rejected_without_commit() {
    // 1. Concurrent HEAD move
    {
        let directory = create_layered_test_repository();
        let mut repository = Repository::open(directory.path()).expect("open repo");
        let stale_head = repository.head().unwrap().unwrap();
        let branch = repository.current_branch().unwrap();
        let snapshot = repository.index_snapshot().unwrap();

        fs::write(directory.path().join("other.txt"), b"concurrent\n").unwrap();
        run_git(directory.path(), &["add", "other.txt"]);
        run_git(directory.path(), &["commit", "-m", "concurrent commit"]);
        let moved_head = repository.head().unwrap().unwrap();

        let source_dir = tempfile::tempdir().unwrap();
        copy_head_to_source_dir(&repository, source_dir.path());
        fs::write(source_dir.path().join("model.usda"), b"#usda 1.0\n// v2\n").unwrap();

        let err = repository
            .create_scoped_commit(ScopedCommitRequest {
                message: "stale head".to_owned(),
                source_directory: source_dir.path().to_path_buf(),
                committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
                expected_head: Some(stale_head.id().clone()),
                expected_branch: branch,
                expected_index_fingerprint: snapshot.fingerprint,
            })
            .expect_err("stale HEAD must fail with ConcurrentChange");
        assert!(matches!(err, Error::ConcurrentChange(_)));
        assert_eq!(repository.head().unwrap().unwrap(), moved_head);
    }

    // 2. Concurrent branch switch (same commit OID, different branch)
    {
        let directory = create_layered_test_repository();
        let mut repository = Repository::open(directory.path()).expect("open repo");
        let head = repository.head().unwrap().unwrap();
        let stale_branch = repository.current_branch().unwrap();
        let snapshot = repository.index_snapshot().unwrap();

        repository
            .create_branch(&BranchName::new("feature/other").unwrap())
            .expect("create other branch");
        run_git(directory.path(), &["checkout", "feature/other"]);

        let source_dir = tempfile::tempdir().unwrap();
        copy_head_to_source_dir(&repository, source_dir.path());
        fs::write(source_dir.path().join("model.usda"), b"#usda 1.0\n// v2\n").unwrap();

        let err = repository
            .create_scoped_commit(ScopedCommitRequest {
                message: "stale branch".to_owned(),
                source_directory: source_dir.path().to_path_buf(),
                committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
                expected_head: Some(head.id().clone()),
                expected_branch: stale_branch,
                expected_index_fingerprint: snapshot.fingerprint,
            })
            .expect_err("branch switch after snapshot must fail with ConcurrentChange");
        assert!(matches!(err, Error::ConcurrentChange(_)));
        assert_eq!(repository.head().unwrap().unwrap(), head);
        assert_eq!(
            repository
                .resolve_revision(&usd_git::RevisionSpec::from("main"))
                .unwrap(),
            head,
            "old branch must not advance when HEAD switched to another branch"
        );
        assert_eq!(
            repository
                .resolve_revision(&usd_git::RevisionSpec::from("feature/other"))
                .unwrap(),
            head,
            "active branch must not advance on stale expected_branch"
        );
    }

    // 3. Concurrent index mutation after snapshot
    {
        let directory = create_layered_test_repository();
        let mut repository = Repository::open(directory.path()).expect("open repo");
        let head = repository.head().unwrap().unwrap();
        let branch = repository.current_branch().unwrap();
        let stale_snapshot = repository.index_snapshot().unwrap();

        fs::write(directory.path().join("staged_late.txt"), b"late stage\n").unwrap();
        run_git(directory.path(), &["add", "staged_late.txt"]);

        let source_dir = tempfile::tempdir().unwrap();
        copy_head_to_source_dir(&repository, source_dir.path());
        fs::write(source_dir.path().join("model.usda"), b"#usda 1.0\n// v2\n").unwrap();

        let err = repository
            .create_scoped_commit(ScopedCommitRequest {
                message: "stale index".to_owned(),
                source_directory: source_dir.path().to_path_buf(),
                committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
                expected_head: Some(head.id().clone()),
                expected_branch: branch,
                expected_index_fingerprint: stale_snapshot.fingerprint,
            })
            .expect_err("index mutation after snapshot must fail with ConcurrentChange");
        assert!(matches!(err, Error::ConcurrentChange(_)));
        assert_eq!(repository.head().unwrap().unwrap(), head);
    }
}

#[test]
fn unauthorized_changed_path_is_rejected_with_scope_violation() {
    let directory = create_layered_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repo");
    let head = repository.head().unwrap().unwrap();
    let branch = repository.current_branch().unwrap();
    let snapshot = repository.index_snapshot().unwrap();

    let source_dir = tempfile::tempdir().unwrap();
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::write(source_dir.path().join("model.usda"), b"#usda 1.0\n// ok\n").unwrap();
    fs::write(
        source_dir.path().join("layers/referenced.usda"),
        b"#usda 1.0\n// unauthorized\n",
    )
    .unwrap();

    let err = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "scope violation".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: Some(head.id().clone()),
            expected_branch: branch,
            expected_index_fingerprint: snapshot.fingerprint,
        })
        .expect_err("unauthorized changed path must fail with ScopeViolation");
    assert!(matches!(
        err,
        Error::ScopeViolation(paths) if paths == vec![PathBuf::from("layers/referenced.usda")]
    ));
    assert_eq!(repository.head().unwrap().unwrap(), head);
}

#[test]
fn unchanged_candidate_tree_is_rejected_with_nothing_to_commit() {
    let directory = create_layered_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repo");
    let head = repository.head().unwrap().unwrap();
    let branch = repository.current_branch().unwrap();
    let snapshot = repository.index_snapshot().unwrap();

    let source_dir = tempfile::tempdir().unwrap();
    copy_head_to_source_dir(&repository, source_dir.path());

    let err = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "no changes".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: Some(head.id().clone()),
            expected_branch: branch,
            expected_index_fingerprint: snapshot.fingerprint,
        })
        .expect_err("unchanged tree must fail with NothingToCommit");
    assert!(matches!(err, Error::NothingToCommit));
    assert_eq!(repository.head().unwrap().unwrap(), head);
}

#[test]
fn index_lock_after_ref_publish_returns_post_commit_reconcile_failed_with_published_revision() {
    let directory = create_layered_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repo");
    let before_head = repository.head().unwrap().unwrap();
    let branch = repository.current_branch().unwrap();
    let snapshot = repository.index_snapshot().unwrap();

    let source_dir = tempfile::tempdir().unwrap();
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::write(
        source_dir.path().join("model.usda"),
        b"#usda 1.0\n(def \"published-before-index-lock\") {}\n",
    )
    .unwrap();

    // Hold `.git/index.lock` so ref CAS publish succeeds while post-commit index write fails.
    let index_lock_path = directory.path().join(".git/index.lock");
    fs::write(&index_lock_path, b"held lock").expect("create .git/index.lock");

    let err = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "publish before index lock".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: Some(before_head.id().clone()),
            expected_branch: branch,
            expected_index_fingerprint: snapshot.fingerprint.clone(),
        })
        .expect_err("held index lock must report PostCommitIndexReconcileFailed");

    let published_revision = match err {
        Error::PostCommitIndexReconcileFailed { revision, detail } => {
            assert!(!detail.is_empty(), "failure detail must not be empty");
            revision
        }
        other => panic!("expected PostCommitIndexReconcileFailed, got {other:?}"),
    };

    assert_ne!(published_revision, *before_head.id());
    let actual_head = repository.head().unwrap().expect("HEAD moved");
    assert_eq!(actual_head.id(), &published_revision);
    assert_eq!(
        repository
            .read_commit(&published_revision)
            .expect("read published commit")
            .message,
        "publish before index lock\n"
    );

    // Clean up the simulated lock and confirm the original index was not corrupted.
    fs::remove_file(&index_lock_path).expect("remove .git/index.lock");
    assert_eq!(
        repository.index_snapshot().unwrap().fingerprint,
        snapshot.fingerprint,
        "failed index lock acquisition must leave existing .git/index intact"
    );
}

#[test]
fn detached_head_scoped_commit_and_scoped_file_deletion_update_head_and_index() {
    let directory = create_layered_test_repository();
    let head_sha =
        String::from_utf8_lossy(&run_git(directory.path(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_owned();
    run_git(directory.path(), &["checkout", "--detach", &head_sha]);

    // Stage an unrelated file that must survive the detached scoped commit.
    fs::write(directory.path().join("unrelated.txt"), b"keep me staged\n").unwrap();
    run_git(directory.path(), &["add", "unrelated.txt"]);

    let mut repository = Repository::open(directory.path()).expect("open detached repo");
    assert!(repository.current_branch().unwrap().is_none());
    let before_head = repository.head().unwrap().expect("detached HEAD exists");
    let before_index = repository.index_snapshot().unwrap();
    let staged_unrelated = before_index
        .entries
        .get(Path::new("unrelated.txt"))
        .expect("unrelated.txt staged")
        .clone();

    let source_dir = tempfile::tempdir().unwrap();
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::remove_file(source_dir.path().join("layers/referenced.usda")).unwrap();

    let result = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "delete layer on detached HEAD".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("layers/referenced.usda")]),
            expected_head: Some(before_head.id().clone()),
            expected_branch: None,
            expected_index_fingerprint: before_index.fingerprint,
        })
        .expect("publish detached scoped commit deleting file");

    assert_ne!(result.revision, *before_head.id());
    assert_eq!(
        result.changed_paths,
        vec![PathBuf::from("layers/referenced.usda")]
    );
    assert!(repository.current_branch().unwrap().is_none());
    assert_eq!(repository.head().unwrap().unwrap().id(), &result.revision);

    let head_entries = repository.head_tree_entries().unwrap();
    assert!(!head_entries.contains_key(Path::new("layers/referenced.usda")));

    let after_index = repository.index_snapshot().unwrap();
    assert!(
        !after_index
            .entries
            .contains_key(Path::new("layers/referenced.usda"))
    );
    assert_eq!(
        after_index.entries.get(Path::new("unrelated.txt")),
        Some(&staged_unrelated),
        "unrelated staged entry must remain intact after scoped deletion"
    );
}

#[test]
fn unchanged_in_scope_path_preserves_pre_staged_index_entry() {
    let directory = create_layered_test_repository();

    // Stage a change to `layers/referenced.usda`, then restore its worktree bytes back to HEAD
    // so `layers/referenced.usda` is unchanged relative to HEAD in the candidate tree while
    // retaining a pre-staged index entry.
    fs::write(
        directory.path().join("layers/referenced.usda"),
        b"#usda 1.0\n// pre-staged user edit\n",
    )
    .unwrap();
    run_git(directory.path(), &["add", "layers/referenced.usda"]);
    fs::write(
        directory.path().join("layers/referenced.usda"),
        b"#usda 1.0\n",
    )
    .unwrap();

    let mut repository = Repository::open(directory.path()).expect("open repository");
    let before_head = repository.head().unwrap().expect("HEAD exists");
    let before_branch = repository.current_branch().unwrap();
    let before_index = repository.index_snapshot().unwrap();
    let pre_staged_layer = before_index
        .entries
        .get(Path::new("layers/referenced.usda"))
        .expect("layers/referenced.usda in index")
        .clone();

    let source_dir = tempfile::tempdir().unwrap();
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::write(
        source_dir.path().join("model.usda"),
        b"#usda 1.0\n(def \"sibling-change\") {}\n",
    )
    .unwrap();

    // Include BOTH `model.usda` (changed) and `layers/referenced.usda` (unchanged vs HEAD)
    // in `committed_paths`.
    let result = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "commit sibling without clobbering unchanged in-scope staged entry".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([
                PathBuf::from("model.usda"),
                PathBuf::from("layers/referenced.usda"),
            ]),
            expected_head: Some(before_head.id().clone()),
            expected_branch: before_branch,
            expected_index_fingerprint: before_index.fingerprint,
        })
        .expect("publish scoped commit");

    assert_eq!(result.changed_paths, vec![PathBuf::from("model.usda")]);

    let after_index = repository.index_snapshot().unwrap();
    assert_eq!(
        after_index.entries.get(Path::new("layers/referenced.usda")),
        Some(&pre_staged_layer),
        "pre-staged index entry on an unchanged in-scope path must not be clobbered"
    );
}

#[test]
fn publish_locks_head_symbolically_and_records_head_reflog() {
    let directory = create_layered_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repository");
    let before_head = repository.head().unwrap().expect("HEAD exists");
    let branch = repository.current_branch().unwrap();
    let snapshot = repository.index_snapshot().unwrap();

    let source_dir = tempfile::tempdir().unwrap();
    copy_head_to_source_dir(&repository, source_dir.path());
    fs::write(
        source_dir.path().join("model.usda"),
        b"#usda 1.0\n(def \"head-guarded\") {}\n",
    )
    .unwrap();

    // Holding `.git/HEAD.lock` simulates a concurrent HEAD switch/checkout in flight.
    // Publish must fail closed with ConcurrentChange and leave refs/heads/main untouched.
    let head_lock_path = directory.path().join(".git/HEAD.lock");
    fs::write(&head_lock_path, b"held head lock").expect("create .git/HEAD.lock");

    let err = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "must not advance branch while HEAD is locked".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: Some(before_head.id().clone()),
            expected_branch: branch.clone(),
            expected_index_fingerprint: snapshot.fingerprint.clone(),
        })
        .expect_err("held HEAD.lock must reject publish with ConcurrentChange");
    assert!(matches!(err, Error::ConcurrentChange(_)));
    assert_eq!(
        repository.head().unwrap().unwrap(),
        before_head,
        "refs/heads/main must remain untouched when HEAD lock is held"
    );
    fs::remove_file(&head_lock_path).expect("remove .git/HEAD.lock");

    // Once HEAD.lock is released, publishing must succeed and append an exact HEAD reflog entry.
    let result = repository
        .create_scoped_commit(ScopedCommitRequest {
            message: "record head reflog entry".to_owned(),
            source_directory: source_dir.path().to_path_buf(),
            committed_paths: BTreeSet::from([PathBuf::from("model.usda")]),
            expected_head: Some(before_head.id().clone()),
            expected_branch: branch,
            expected_index_fingerprint: snapshot.fingerprint,
        })
        .expect("publish scoped commit after releasing HEAD.lock");

    let reflog_output = run_git_status_output(directory.path(), &["reflog", "HEAD", "-n", "1"]);
    assert!(
        reflog_output.status.success(),
        "git reflog HEAD must succeed"
    );
    let reflog_line = String::from_utf8_lossy(&reflog_output.stdout);
    assert!(
        reflog_line.contains("commit: record head reflog entry"),
        "expected HEAD reflog to record commit message, got: {reflog_line:?}"
    );
    let head_log =
        fs::read_to_string(directory.path().join(".git/logs/HEAD")).expect("read .git/logs/HEAD");
    let last_line = head_log.lines().last().expect("HEAD reflog has an entry");
    assert!(
        last_line.starts_with(&format!("{} {} ", before_head.id(), result.revision)),
        "expected HEAD reflog chain {} -> {}, got: {last_line:?}",
        before_head.id(),
        result.revision
    );
}

#[test]
fn blob_id_for_bytes_and_read_blob_at_revision_match_tree_and_enforce_confinement() {
    let directory = create_layered_test_repository();
    let repository = Repository::open(directory.path()).expect("open repository");
    let head = repository.head().unwrap().expect("HEAD exists");
    let head_entries = repository.head_tree_entries().unwrap();

    let model_bytes = repository
        .read_blob_at_revision(head.id(), Path::new("model.usda"))
        .expect("read root blob")
        .expect("model.usda exists in HEAD");
    assert_eq!(
        repository
            .blob_id_for_bytes(&model_bytes)
            .expect("compute blob id"),
        head_entries
            .get(Path::new("model.usda"))
            .expect("model.usda in HEAD tree")
            .object_id
    );

    let nested_bytes = repository
        .read_blob_at_revision(head.id(), Path::new("layers/referenced.usda"))
        .expect("read nested blob")
        .expect("layers/referenced.usda exists in HEAD");
    assert_eq!(nested_bytes, b"#usda 1.0\n");
    assert_eq!(
        repository
            .blob_id_for_bytes(&nested_bytes)
            .expect("compute nested blob id"),
        head_entries
            .get(Path::new("layers/referenced.usda"))
            .expect("layers/referenced.usda in HEAD tree")
            .object_id
    );

    assert_eq!(
        repository
            .read_blob_at_revision(head.id(), Path::new("does/not/exist.usda"))
            .expect("read missing blob"),
        None
    );
    assert_eq!(
        repository
            .read_blob_at_revision(head.id(), Path::new("layers"))
            .expect("read directory path"),
        None
    );

    assert!(matches!(
        repository.read_blob_at_revision(head.id(), Path::new("../outside.usda")),
        Err(Error::InvalidPath(_))
    ));
    assert!(matches!(
        repository.read_blob_at_revision(head.id(), Path::new("/abs/model.usda")),
        Err(Error::InvalidPath(_))
    ));
    assert!(matches!(
        repository.read_blob_at_revision(head.id(), Path::new("")),
        Err(Error::InvalidPath(_))
    ));
}
