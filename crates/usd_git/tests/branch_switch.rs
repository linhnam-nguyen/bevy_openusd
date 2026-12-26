use std::fs;
use std::path::PathBuf;
use std::process::Command;

use project_support::create_test_repository;
use project_support::run_git;
use usd_git::BranchInfo;
use usd_git::BranchName;
use usd_git::BranchSwitchOutcome;
use usd_git::Error;
use usd_git::GitRepository;
use usd_git::Repository;

#[test]
fn reports_non_ignored_untracked_worktree_state() {
    let directory = create_test_repository();
    let repository = Repository::open(directory.path()).expect("open repository");

    fs::write(directory.path().join("untracked.usda"), b"#usda 1.0\n").unwrap();
    assert!(
        repository
            .working_tree_status()
            .expect("read worktree status")
            .dirty
    );
}

#[test]
fn switches_existing_local_branch_without_stashing_or_discarding_work() {
    let directory = create_test_repository();
    run_git(directory.path(), &["branch", "feature/switch"]);
    run_git(directory.path(), &["checkout", "feature/switch"]);
    fs::write(directory.path().join("feature.usda"), b"#usda 1.0\n").unwrap();
    run_git(directory.path(), &["add", "feature.usda"]);
    run_git(directory.path(), &["commit", "-m", "feature branch"]);
    run_git(directory.path(), &["checkout", "main"]);

    let mut repository = Repository::open(directory.path()).expect("open repository");
    assert_eq!(
        repository
            .switch_branch(&BranchName::new("feature/switch").unwrap())
            .expect("switch clean worktree"),
        BranchSwitchOutcome::Switched {
            from: Some("main".to_owned()),
            to: "feature/switch".to_owned(),
        }
    );
    assert_eq!(
        repository.current_branch().unwrap().as_deref(),
        Some("feature/switch")
    );
    assert!(directory.path().join("feature.usda").is_file());
}

#[test]
fn branch_switch_rejects_invalid_missing_and_dirty_requests() {
    let directory = create_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repository");

    assert!(matches!(
        BranchName::new("bad branch"),
        Err(Error::InvalidBranchName(_))
    ));
    assert!(matches!(
        repository.switch_branch(&BranchName::new("missing").unwrap()),
        Err(Error::BranchNotFound(name)) if name == "missing"
    ));

    fs::write(directory.path().join("untracked.usda"), b"dirty\n").unwrap();
    run_git(directory.path(), &["branch", "feature/dirty"]);
    assert!(matches!(
        repository.switch_branch(&BranchName::new("feature/dirty").unwrap()),
        Err(Error::DirtyWorkingTree)
    ));
}

#[test]
fn switching_to_the_current_branch_is_a_noop() {
    let directory = create_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repository");

    assert_eq!(
        repository
            .switch_branch(&BranchName::new("main").unwrap())
            .unwrap(),
        BranchSwitchOutcome::Unchanged {
            branch: "main".to_owned()
        }
    );
}

#[test]
fn ignored_cache_and_recovery_changes_keep_branch_switch_eligible() {
    let directory = create_test_repository();
    fs::write(
        directory.path().join(".gitignore"),
        ".usdhub/cache/\n.usdhub/recovery/\n",
    )
    .unwrap();
    run_git(directory.path(), &["add", ".gitignore"]);
    run_git(
        directory.path(),
        &["commit", "-m", "ignore local Project state"],
    );
    run_git(directory.path(), &["branch", "feature"]);
    fs::create_dir_all(directory.path().join(".usdhub/cache")).unwrap();
    fs::create_dir_all(directory.path().join(".usdhub/recovery")).unwrap();
    fs::write(directory.path().join(".usdhub/cache/object"), b"cache").unwrap();
    fs::write(
        directory.path().join(".usdhub/recovery/checkpoint"),
        b"recovery",
    )
    .unwrap();

    let mut repository = Repository::open(directory.path()).expect("open repository");
    assert!(
        !repository
            .working_tree_status()
            .expect("read ignored worktree status")
            .dirty
    );
    assert!(matches!(
        repository
            .switch_branch(&BranchName::new("feature").unwrap())
            .expect("switch with ignored local state"),
        BranchSwitchOutcome::Switched { .. }
    ));
}

#[test]
fn creates_and_deletes_local_branches_with_expected_guards() {
    let directory = create_test_repository();
    let mut repository = Repository::open(directory.path()).expect("open repository");
    let head = repository.head().unwrap().expect("HEAD exists");

    let created = repository
        .create_branch(&BranchName::new("feature/local").unwrap())
        .expect("create local branch");
    assert_eq!(
        created,
        BranchInfo {
            name: "feature/local".to_owned(),
            tip: head.id().clone(),
            is_current: false,
        }
    );
    assert_eq!(
        repository.current_branch().unwrap().as_deref(),
        Some("main")
    );
    assert!(
        repository
            .branches()
            .unwrap()
            .iter()
            .any(|branch| branch.name == "feature/local" && branch.tip == *head.id())
    );

    assert!(matches!(
        repository.create_branch(&BranchName::new("feature/local").unwrap()),
        Err(Error::BranchAlreadyExists(name)) if name == "feature/local"
    ));
    assert!(matches!(
        repository.create_branch(&BranchName::new("main").unwrap()),
        Err(Error::BranchAlreadyExists(name)) if name == "main"
    ));

    assert!(matches!(
        repository.delete_branch(&BranchName::new("main").unwrap()),
        Err(Error::CannotDeleteCurrentBranch(name)) if name == "main"
    ));
    assert!(matches!(
        repository.delete_branch(&BranchName::new("does-not-exist").unwrap()),
        Err(Error::BranchNotFound(name)) if name == "does-not-exist"
    ));

    repository
        .delete_branch(&BranchName::new("feature/local").unwrap())
        .expect("delete inactive local branch");
    assert!(
        !repository
            .branches()
            .unwrap()
            .iter()
            .any(|branch| branch.name == "feature/local")
    );
}

#[test]
fn create_branch_rejects_unborn_head() {
    let directory = tempfile::tempdir().expect("create unborn repository");
    let mut repository = Repository::init(directory.path()).expect("init repository");

    assert!(matches!(
        repository.create_branch(&BranchName::new("feature/unborn").unwrap()),
        Err(Error::UnbornHead)
    ));
}

#[test]
fn switch_branch_rejects_conflicted_index_before_checkout() {
    let directory = create_test_repository();
    run_git(directory.path(), &["branch", "feature/clean"]);
    run_git(directory.path(), &["checkout", "-b", "feature/conflict"]);
    fs::write(
        directory.path().join("model.usda"),
        b"#usda 1.0\n(def \"conflict-a\") {}\n",
    )
    .unwrap();
    run_git(directory.path(), &["add", "model.usda"]);
    run_git(directory.path(), &["commit", "-m", "conflict side a"]);

    run_git(directory.path(), &["checkout", "main"]);
    fs::write(
        directory.path().join("model.usda"),
        b"#usda 1.0\n(def \"conflict-b\") {}\n",
    )
    .unwrap();
    run_git(directory.path(), &["add", "model.usda"]);
    run_git(directory.path(), &["commit", "-m", "conflict side b"]);

    let merge = Command::new("git")
        .args(["merge", "feature/conflict"])
        .current_dir(directory.path())
        .output()
        .expect("run conflicting merge");
    assert!(!merge.status.success(), "merge must conflict");

    let mut repository = Repository::open(directory.path()).expect("open conflicted repo");
    let before_head = repository.head().unwrap().expect("HEAD exists");
    let before_fingerprint = repository.index_snapshot().unwrap().fingerprint;

    let err = repository
        .switch_branch(&BranchName::new("feature/clean").unwrap())
        .expect_err("switch_branch must reject conflicted index");
    assert!(matches!(
        err,
        Error::ConflictedIndex(paths) if paths == vec![PathBuf::from("model.usda")]
    ));
    assert_eq!(
        repository.current_branch().unwrap().as_deref(),
        Some("main")
    );
    assert_eq!(repository.head().unwrap().unwrap(), before_head);
    assert_eq!(
        repository.index_snapshot().unwrap().fingerprint,
        before_fingerprint
    );
}
