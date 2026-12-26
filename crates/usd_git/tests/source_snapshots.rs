use std::fs;
use std::path::Path;
use std::process::Command;

use project_support::create_layered_test_repository;
use project_support::run_git;
use usd_git::BranchName;
use usd_git::Error;
use usd_git::GitRepository;
use usd_git::Repository;
use usd_git::RevisionId;
use usd_git::SOURCE_SNAPSHOT_REF_PREFIX;
use usd_git::SOURCE_SNAPSHOT_REFSPEC;

fn write_source_fixture(root: &Path, main_content: &[u8], nested_content: &[u8]) {
    fs::create_dir_all(root.join("nested")).expect("create nested source dir");
    fs::write(root.join("source.ifc"), main_content).expect("write source fixture");
    fs::write(root.join("nested/metadata.json"), nested_content)
        .expect("write nested source fixture");
}

fn git_binary_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[test]
fn creates_idempotent_protected_source_snapshot_without_mutating_head_index_or_worktree() {
    let repo_dir = create_layered_test_repository();
    let mut repository = Repository::open(repo_dir.path()).expect("open repository");

    let head_before = repository.head().expect("read HEAD before");
    let branch_before = repository.current_branch().expect("read branch before");
    let index_before = repository
        .index_snapshot()
        .expect("read index snapshot before");
    let model_before = fs::read(repo_dir.path().join("model.usda")).expect("read worktree file");

    let source_dir = tempfile::tempdir().expect("create source fixture dir");
    write_source_fixture(
        source_dir.path(),
        b"ISO-10303-21;\n/* v1 */\n",
        b"{\"version\":1}\n",
    );

    let created = repository
        .create_source_snapshot("arch_main", source_dir.path(), "import arch_main baseline")
        .expect("create source snapshot");
    assert_eq!(created.model_id, "arch_main");
    assert_eq!(
        created.ref_name,
        format!(
            "{SOURCE_SNAPSHOT_REF_PREFIX}arch_main/{}",
            created.snapshot_id
        )
    );

    assert_eq!(repository.head().expect("read HEAD after"), head_before);
    assert_eq!(
        repository.current_branch().expect("read branch after"),
        branch_before
    );
    assert_eq!(
        repository
            .index_snapshot()
            .expect("read index snapshot after"),
        index_before
    );
    assert_eq!(
        fs::read(repo_dir.path().join("model.usda")).expect("read worktree file after"),
        model_before
    );
    assert!(!repository.is_dirty().expect("worktree stays clean"));

    let repeated = repository
        .create_source_snapshot("arch_main", source_dir.path(), "import arch_main baseline")
        .expect("repeat identical source snapshot");
    assert_eq!(repeated, created);

    assert!(matches!(
        repository.create_source_snapshot("../escape", source_dir.path(), "invalid model id"),
        Err(Error::InvalidSourceSnapshotRef(_))
    ));
    assert!(matches!(
        repository.create_source_snapshot("a/b", source_dir.path(), "invalid slash model id"),
        Err(Error::InvalidSourceSnapshotRef(_))
    ));
    assert!(matches!(
        repository.create_source_snapshot("bad name", source_dir.path(), "invalid space model id"),
        Err(Error::InvalidSourceSnapshotRef(_))
    ));
}

#[test]
fn creates_source_snapshot_in_unborn_repository_without_user_identity() {
    let repo_dir = tempfile::tempdir().expect("create empty repo dir");
    let mut repository = Repository::init(repo_dir.path()).expect("init repository");

    let source_dir = tempfile::tempdir().expect("create source dir");
    write_source_fixture(source_dir.path(), b"raw-source-bytes", b"{}");

    let snapshot = repository
        .create_source_snapshot("struct_v1", source_dir.path(), "initial baseline")
        .expect("create snapshot without user config");
    assert!(repository.head().expect("HEAD remains unborn").is_none());

    let verified = repository
        .verify_source_snapshot(&snapshot.ref_name, &snapshot.snapshot_id)
        .expect("verify snapshot in unborn repo");
    assert_eq!(verified.file_count, 2);
}

#[test]
fn verifies_and_materializes_source_snapshot_and_detects_missing_or_mismatched_refs() {
    let repo_dir = create_layered_test_repository();
    let mut repository = Repository::open(repo_dir.path()).expect("open repository");

    let source_dir = tempfile::tempdir().expect("create source dir");
    let primary_bytes = b"ISO-10303-21;\nDATA;\nENDSEC;\n";
    let nested_bytes = b"{\"schema\":\"IFC4\"}\n";
    write_source_fixture(source_dir.path(), primary_bytes, nested_bytes);

    let snapshot = repository
        .create_source_snapshot("mep_core", source_dir.path(), "mep_core baseline")
        .expect("create source snapshot");

    let verification = repository
        .verify_source_snapshot(&snapshot.ref_name, &snapshot.snapshot_id)
        .expect("verify valid source snapshot");
    assert_eq!(verification.ref_name, snapshot.ref_name);
    assert_eq!(verification.snapshot_id, snapshot.snapshot_id);
    assert_eq!(verification.file_count, 2);

    let missing_ref = format!("{SOURCE_SNAPSHOT_REF_PREFIX}mep_core/{}", "0".repeat(40));
    assert!(matches!(
        repository.verify_source_snapshot(&missing_ref, &snapshot.snapshot_id),
        Err(Error::SourceSnapshotNotFound(ref_name)) if ref_name == missing_ref
    ));

    let wrong_id = RevisionId::new("f".repeat(40));
    assert!(matches!(
        repository.verify_source_snapshot(&snapshot.ref_name, &wrong_id),
        Err(Error::SourceSnapshotMismatch { expected, actual })
            if expected == wrong_id && actual == snapshot.snapshot_id
    ));

    // A forged ref whose embedded <snapshot_hex> disagrees with the target commit ID
    // must fail closed on both verification and materialization.
    let forged_hex = "a".repeat(40);
    let forged_ref = format!("{SOURCE_SNAPSHOT_REF_PREFIX}mep_core/{forged_hex}");
    run_git(
        repo_dir.path(),
        &["update-ref", &forged_ref, snapshot.snapshot_id.as_str()],
    );
    assert!(matches!(
        repository.verify_source_snapshot(&forged_ref, &snapshot.snapshot_id),
        Err(Error::SourceSnapshotMismatch { expected, actual })
            if expected == snapshot.snapshot_id && actual.as_str() == forged_hex
    ));
    let forged_out = tempfile::tempdir().expect("create forged materialize dir");
    assert!(matches!(
        repository.materialize_source_snapshot(
            &forged_ref,
            &snapshot.snapshot_id,
            forged_out.path(),
        ),
        Err(Error::SourceSnapshotMismatch { expected, actual })
            if expected == snapshot.snapshot_id && actual.as_str() == forged_hex
    ));

    assert!(matches!(
        repository.verify_source_snapshot("refs/heads/main", &snapshot.snapshot_id),
        Err(Error::InvalidSourceSnapshotRef(_))
    ));

    let materialized_dir = tempfile::tempdir().expect("create materialization dir");
    let materialized = repository
        .materialize_source_snapshot(
            &snapshot.ref_name,
            &snapshot.snapshot_id,
            materialized_dir.path(),
        )
        .expect("materialize source snapshot");
    assert_eq!(materialized.revision, snapshot.snapshot_id);
    assert_eq!(materialized.file_count, 2);
    assert_eq!(
        fs::read(materialized.root.join("source.ifc")).expect("read materialized primary"),
        primary_bytes
    );
    assert_eq!(
        fs::read(materialized.root.join("nested/metadata.json")).expect("read materialized nested"),
        nested_bytes
    );

    assert!(matches!(
        repository.materialize_source_snapshot(
            &snapshot.ref_name,
            &snapshot.snapshot_id,
            materialized_dir.path(),
        ),
        Err(Error::DestinationNotEmpty(_))
    ));
}

#[test]
fn preserves_distinct_branch_source_snapshots_for_same_model_across_branch_switches() {
    let repo_dir = create_layered_test_repository();
    let mut repository = Repository::open(repo_dir.path()).expect("open repository");

    let source_a = tempfile::tempdir().expect("create source A");
    write_source_fixture(
        source_a.path(),
        b"branch-main-ifc",
        b"{\"branch\":\"main\"}",
    );
    let snap_main = repository
        .create_source_snapshot("building_a", source_a.path(), "main source import")
        .expect("create main snapshot");

    let feature = BranchName::new("feature/alt-source").expect("valid branch name");
    repository.create_branch(&feature).expect("create branch");
    repository
        .switch_branch(&feature)
        .expect("switch to feature branch");

    let source_b = tempfile::tempdir().expect("create source B");
    write_source_fixture(
        source_b.path(),
        b"branch-feature-ifc",
        b"{\"branch\":\"feature\"}",
    );
    let snap_feature = repository
        .create_source_snapshot("building_a", source_b.path(), "feature source import")
        .expect("create feature snapshot");
    assert_ne!(snap_main.snapshot_id, snap_feature.snapshot_id);

    let main_branch = BranchName::new("main").expect("valid main branch");
    repository
        .switch_branch(&main_branch)
        .expect("switch back to main");

    repository
        .verify_source_snapshot(&snap_main.ref_name, &snap_main.snapshot_id)
        .expect("main snapshot still verifiable");
    repository
        .verify_source_snapshot(&snap_feature.ref_name, &snap_feature.snapshot_id)
        .expect("feature snapshot still verifiable after switching back to main");

    let out_feature = tempfile::tempdir().expect("create feature materialize dir");
    repository
        .materialize_source_snapshot(
            &snap_feature.ref_name,
            &snap_feature.snapshot_id,
            out_feature.path(),
        )
        .expect("materialize feature snapshot from main");
    assert_eq!(
        fs::read(out_feature.path().join("source.ifc")).expect("read feature snapshot bytes"),
        b"branch-feature-ifc"
    );
}

#[test]
fn create_source_snapshot_configures_remote_refspec_idempotently_and_noops_without_remotes() {
    let repo_dir = create_layered_test_repository();
    let mut repository = Repository::open(repo_dir.path()).expect("open repository");

    let source_dir = tempfile::tempdir().expect("create source fixture");
    write_source_fixture(source_dir.path(), b"local-only-source", b"{\"local\":true}");

    let config_before =
        fs::read_to_string(repo_dir.path().join(".git/config")).expect("read config before");
    let _ = repository
        .create_source_snapshot("local_model", source_dir.path(), "local-only import")
        .expect("create snapshot without remotes");
    let config_after_local =
        fs::read_to_string(repo_dir.path().join(".git/config")).expect("read config after local");
    assert_eq!(
        config_after_local, config_before,
        "local-only repository config must not be modified when no remotes exist"
    );

    run_git(
        repo_dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );

    let _ = repository
        .create_source_snapshot("local_model", source_dir.path(), "remote-aware import")
        .expect("create snapshot with origin remote");
    let _ = repository
        .create_source_snapshot("local_model", source_dir.path(), "remote-aware import 2")
        .expect("second snapshot call must not duplicate refspec");

    let config_contents =
        fs::read_to_string(repo_dir.path().join(".git/config")).expect("read local git config");
    assert_eq!(
        config_contents.matches(SOURCE_SNAPSHOT_REFSPEC).count(),
        1,
        "refspec should be written once:\n{config_contents}"
    );
}

#[test]
fn protected_source_snapshots_survive_real_git_gc_and_transfer_on_clone_fetch() {
    let source_repo_dir = create_layered_test_repository();
    let mut source_repo = Repository::open(source_repo_dir.path()).expect("open source repo");

    let fixture_dir = tempfile::tempdir().expect("create fixture dir");
    let primary_bytes = b"ISO-10303-21;\n/* gc-reachability-check */\n";
    let nested_bytes = b"{\"portable\":true}\n";
    write_source_fixture(fixture_dir.path(), primary_bytes, nested_bytes);

    let snapshot = source_repo
        .create_source_snapshot("campus_west", fixture_dir.path(), "campus_west import")
        .expect("create snapshot");

    if git_binary_available() {
        run_git(source_repo_dir.path(), &["gc", "--prune=now"]);

        let reopened_source =
            Repository::open(source_repo_dir.path()).expect("reopen source after gc");
        let after_gc = reopened_source
            .verify_source_snapshot(&snapshot.ref_name, &snapshot.snapshot_id)
            .expect("protected ref survives git gc --prune=now");
        assert_eq!(after_gc.file_count, 2);

        let clone_parent = tempfile::tempdir().expect("create clone parent");
        let clone_path = clone_parent.path().join("cloned");
        run_git(
            clone_parent.path(),
            &[
                "clone",
                source_repo_dir
                    .path()
                    .to_str()
                    .expect("utf-8 source repo path"),
                clone_path.to_str().expect("utf-8 clone path"),
            ],
        );

        let mut cloned_repo = Repository::open(&clone_path).expect("open fresh clone");
        let local_fixture = tempfile::tempdir().expect("create local fixture in clone");
        write_source_fixture(local_fixture.path(), b"clone-local", b"{}");
        let _ = cloned_repo
            .create_source_snapshot("clone_local", local_fixture.path(), "wire origin refspec")
            .expect("creating snapshot on clone wires origin source-snapshot fetch refspec");

        run_git(&clone_path, &["fetch", "origin"]);

        let cloned_after_fetch = Repository::open(&clone_path).expect("reopen clone after fetch");
        let fetched_verification = cloned_after_fetch
            .verify_source_snapshot(&snapshot.ref_name, &snapshot.snapshot_id)
            .expect("git fetch transfers protected source snapshot refs");
        assert_eq!(fetched_verification.file_count, 2);

        let fetched_out = tempfile::tempdir().expect("create fetched materialize dir");
        cloned_after_fetch
            .materialize_source_snapshot(
                &snapshot.ref_name,
                &snapshot.snapshot_id,
                fetched_out.path(),
            )
            .expect("materialize fetched snapshot");
        assert_eq!(
            fs::read(fetched_out.path().join("source.ifc")).expect("read fetched primary"),
            primary_bytes
        );
        assert_eq!(
            fs::read(fetched_out.path().join("nested/metadata.json")).expect("read fetched nested"),
            nested_bytes
        );
    }
}
