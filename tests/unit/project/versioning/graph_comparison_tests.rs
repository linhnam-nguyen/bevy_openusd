use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use project_protocol::{
    CommitGraphRef, CommitGraphRefKind, CommitGraphRequest, ComparisonAvailability,
    PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION, ProjectCommitTarget, ProjectWriteError,
    RevisionComparisonRequest, RevisionComparisonTarget, WorkingTreeState,
};
use tempfile::tempdir;
use usd_bevy::LiveRevision;
use usd_project::{ProjectId, ProjectRoot, SceneId};

use crate::document::runtime::authority::{
    ProjectRuntimeAuthority, ProjectRuntimeLiveSummary, ProjectRuntimeSnapshot,
};
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::service::{
    CommitHistoryError, ProjectApplicationService, ProjectPublicationCoordinator,
};
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::SEMANTIC_CACHE_RELATIVE_PATH;

struct StaticLiveAuthority {
    summary: ProjectRuntimeLiveSummary,
}

impl ProjectRuntimeAuthority for StaticLiveAuthority {
    fn inspect_live_state(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
    ) -> Result<Option<ProjectRuntimeLiveSummary>, ProjectWriteError> {
        Ok(Some(self.summary.clone()))
    }

    fn begin_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _target: &ProjectCommitTarget,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }

    fn finish_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _revision: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        Ok(())
    }

    fn validate_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        Ok(())
    }

    fn abort_commit(&self, _project_root: &Path, _project_id: ProjectId, _lease_id: &str) {}

    fn snapshot_for_export(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _scene_id: SceneId,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }
}

struct TestProject {
    _dir: tempfile::TempDir,
    registry_path: PathBuf,
    project_root: PathBuf,
    service: ProjectApplicationService,
    project_id: ProjectId,
    scene_id: SceneId,
    scene_path: PathBuf,
}

fn create_test_project(name: &str) -> TestProject {
    let dir = tempdir().expect("create temp workspace");
    let parent = dir.path().join("projects");
    fs::create_dir(&parent).expect("create projects parent");
    let registry_path = dir.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).expect("open service");
    let project = service
        .create_project(&parent, name)
        .expect("create project");
    let project_root = parent.join(name);
    let manifest = ManifestStore::read_validated(&project_root).expect("valid manifest");
    let ProjectRoot::Scene(scene_id) = manifest.raw().root else {
        panic!("expected ProjectRoot::Scene");
    };
    let scene = manifest.scene(scene_id).expect("root scene entry");
    let scene_path =
        ProjectStorageLayout::new(&project_root).readable_scene_path(manifest.raw(), scene);
    TestProject {
        _dir: dir,
        registry_path,
        project_root,
        service,
        project_id: project.id,
        scene_id,
        scene_path,
    }
}

fn graph_req(
    project_id: ProjectId,
    branch: Option<String>,
    cursor: Option<String>,
    page_size: u32,
    query_generation: u64,
) -> CommitGraphRequest {
    CommitGraphRequest {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        branch,
        cursor,
        page_size,
        query_generation,
    }
}

fn compare_req(
    project_id: ProjectId,
    baseline: RevisionComparisonTarget,
    target: RevisionComparisonTarget,
    query_generation: u64,
) -> RevisionComparisonRequest {
    RevisionComparisonRequest {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        baseline,
        target,
        query_generation,
    }
}

fn render_engineering_scene(
    scene_id: SceneId,
    pump_flow_rate: f64,
    pump_translate_x: f64,
    include_valve: bool,
) -> String {
    let valve = if include_valve {
        r#"
    def Xform "Valve_01" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "valve-001"
                string name = "Isolation Valve"
            }
        }
    )
    {
        double3 xformOp:translate = (4, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom double customDiameterMm = 150.0
    }
"#
    } else {
        ""
    };

    format!(
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "SceneRoot" (
    customData = {{
        int usdhub:sceneSchemaVersion = 2
        string usdhub:sceneId = "{scene_id}"
    }}
)
{{
    def Xform "Pump_01" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "pump-001"
                string name = "Main Pump"
            }}
        }}
    )
    {{
        double3 xformOp:translate = ({pump_translate_x}, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom double customFlowRate = {pump_flow_rate}

        def Mesh "Housing"
        {{
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }}
    }}
{valve}}}
"#
    )
}

fn run_git(project_root: &Path, args: &[&str], env_pairs: &[(&str, &str)]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(project_root)
        .args([
            "-c",
            "user.name=Test Engineer",
            "-c",
            "user.email=test@example.com",
        ])
        .args(args);
    for (key, value) in env_pairs {
        cmd.env(key, value);
    }
    let output = cmd.output().expect("spawn git command");
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_commit_all(project_root: &Path, message: &str, epoch_secs: i64) -> String {
    run_git(project_root, &["add", "-A"], &[]);
    let timestamp = format!("{epoch_secs} +0000");
    run_git(
        project_root,
        &["commit", "-m", message],
        &[
            ("GIT_AUTHOR_DATE", &timestamp),
            ("GIT_COMMITTER_DATE", &timestamp),
        ],
    );
    run_git(project_root, &["rev-parse", "HEAD"], &[])
}

fn setup_multi_branch_project() -> (TestProject, String, (String, String, String, String)) {
    let proj = create_test_project("Graph Dag Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();
    let c1 = git_commit_all(&proj.project_root, "Initial pump layout", 1_700_000_100);
    run_git(&proj.project_root, &["tag", "v1.0", &c1], &[]);

    let main_branch = run_git(
        &proj.project_root,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        &[],
    );
    run_git(&proj.project_root, &["checkout", "-b", "feature"], &[]);
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, true),
    )
    .unwrap();
    let c2 = git_commit_all(&proj.project_root, "Add isolation valve", 1_700_000_200);

    run_git(&proj.project_root, &["checkout", &main_branch], &[]);
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 20.0, 1.0, false),
    )
    .unwrap();
    let c3 = git_commit_all(&proj.project_root, "Increase pump flow rate", 1_700_000_300);

    // Deterministic 2-parent merge commit combining c3 (parent 1) and c2 (parent 2)
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 20.0, 1.0, true),
    )
    .unwrap();
    run_git(&proj.project_root, &["add", "-A"], &[]);
    let merged_tree = run_git(&proj.project_root, &["write-tree"], &[]);
    let merge_ts = "1700000400 +0000";
    let c4 = run_git(
        &proj.project_root,
        &[
            "commit-tree",
            &merged_tree,
            "-p",
            &c3,
            "-p",
            &c2,
            "-m",
            "Merge feature into main",
        ],
        &[
            ("GIT_AUTHOR_DATE", merge_ts),
            ("GIT_COMMITTER_DATE", merge_ts),
        ],
    );
    run_git(
        &proj.project_root,
        &["update-ref", &format!("refs/heads/{main_branch}"), &c4],
        &[],
    );
    run_git(&proj.project_root, &["tag", "v2.0", &c4], &[]);
    (proj, main_branch, (c1, c2, c3, c4))
}

#[test]
fn commit_graph_multi_branch_merge_tags_and_pagination() {
    let (proj, main_branch, (c1, c2, c3, c4)) = setup_multi_branch_project();
    let cancelled = AtomicBool::new(false);

    let page1 = proj
        .service
        .commit_graph(graph_req(proj.project_id, None, None, 2, 1), &cancelled)
        .expect("page 1 commit graph succeeds");
    assert_eq!(page1.head_commit_id.as_deref(), Some(c4.as_str()));
    assert_eq!(page1.entries.len(), 2);
    assert!(page1.pagination.has_more);
    assert_eq!(page1.pagination.total_loaded, 2);

    let wt = page1
        .working_tree
        .as_ref()
        .expect("page 1 includes working tree");
    assert_eq!(wt.state, WorkingTreeState::Clean);
    assert_eq!(wt.comparison_availability, ComparisonAvailability::Ready);
    assert_eq!(wt.head_commit_id.as_deref(), Some(c4.as_str()));

    let merge = &page1.entries[0];
    assert_eq!(merge.commit_id, c4);
    assert_eq!(merge.short_hash, &c4[..7]);
    assert!(merge.timestamp_label.ends_with(" UTC"));
    assert_eq!(merge.chronology_epoch_secs, 1_700_000_400);
    assert_eq!(
        merge.refs,
        vec![
            CommitGraphRef {
                kind: CommitGraphRefKind::Head,
                name: "HEAD".to_owned()
            },
            CommitGraphRef {
                kind: CommitGraphRefKind::Branch,
                name: main_branch
            },
            CommitGraphRef {
                kind: CommitGraphRefKind::Tag,
                name: "v2.0".to_owned()
            },
        ]
    );
    assert_eq!(merge.parents.len(), 2);
    assert!(merge.parents[0].loaded_in_page && !merge.parents[1].loaded_in_page);
    assert_eq!(
        merge.default_baseline_commit_id.as_deref(),
        Some(c3.as_str())
    );
    assert_eq!(merge.comparison_availability, ComparisonAvailability::Ready);
    assert!(page1.pagination.unloaded_parent_ids.contains(&c2));
    assert!(page1.pagination.unloaded_parent_ids.contains(&c1));

    let page2 = proj
        .service
        .commit_graph(
            graph_req(
                proj.project_id,
                None,
                page1.pagination.next_cursor.clone(),
                2,
                2,
            ),
            &cancelled,
        )
        .expect("page 2 commit graph succeeds");
    assert!(page2.working_tree.is_none());
    assert_eq!(page2.entries.len(), 2);
    assert!(!page2.pagination.has_more && page2.pagination.next_cursor.is_none());
    assert_eq!(page2.pagination.total_loaded, 4);

    let ids: Vec<_> = page1
        .entries
        .iter()
        .chain(page2.entries.iter())
        .map(|entry| entry.commit_id.clone())
        .collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(
        ids.into_iter().collect::<HashSet<_>>(),
        HashSet::from([c1.clone(), c2, c3, c4])
    );

    let initial = page2
        .entries
        .iter()
        .find(|entry| entry.commit_id == c1)
        .unwrap();
    assert!(initial.default_baseline_commit_id.is_none() && initial.parents.is_empty());
    assert!(initial.refs.contains(&CommitGraphRef {
        kind: CommitGraphRefKind::Tag,
        name: "v1.0".to_owned(),
    }));
}

#[test]
fn initial_commit_and_merge_parent_baseline_switching() {
    let (proj, _main_branch, (c1, c2, c3, c4)) = setup_multi_branch_project();
    let cancelled = AtomicBool::new(false);

    let initial = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Empty,
                RevisionComparisonTarget::Commit { commit_id: c1 },
                10,
            ),
            &cancelled,
        )
        .expect("initial commit comparison succeeds");
    assert_eq!(
        initial.available_baselines,
        vec![RevisionComparisonTarget::Empty]
    );
    assert_eq!(
        initial.comparison_id,
        initial.result.identity.to_canonical_key()
    );
    assert!(initial.working_tree_persistence.is_none());
    assert_eq!(initial.result.summary.instances.created, 1);
    assert_eq!(initial.result.summary.instances.modified, 0);

    let p1 = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Commit {
                    commit_id: c3.clone(),
                },
                RevisionComparisonTarget::Commit {
                    commit_id: c4.clone(),
                },
                11,
            ),
            &cancelled,
        )
        .expect("merge parent-1 comparison succeeds");
    assert_eq!(
        p1.available_baselines,
        vec![
            RevisionComparisonTarget::Commit { commit_id: c3 },
            RevisionComparisonTarget::Commit {
                commit_id: c2.clone()
            },
        ]
    );
    assert_eq!(p1.result.summary.instances.created, 1);
    assert_eq!(p1.result.summary.instances.modified, 0);
    assert_eq!(p1.result.summary.instances.unchanged, 1);

    let p2 = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Commit { commit_id: c2 },
                RevisionComparisonTarget::Commit { commit_id: c4 },
                12,
            ),
            &cancelled,
        )
        .expect("merge parent-2 comparison succeeds");
    assert_eq!(p2.available_baselines, p1.available_baselines);
    assert_eq!(p2.result.summary.instances.created, 0);
    assert_eq!(p2.result.summary.instances.modified, 1);
    assert_eq!(p2.result.summary.instances.unchanged, 1);
    assert_ne!(p1.comparison_id, p2.comparison_id);
}

#[test]
fn working_tree_single_count_invariant_preserves_disk_files() {
    let proj = create_test_project("Working Tree Invariant");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();
    let head = git_commit_all(&proj.project_root, "Baseline pump", 1_700_004_000);

    // Stage edit 1 (flow=20), then modify worktree further (flow=30).
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 20.0, 1.0, false),
    )
    .unwrap();
    run_git(&proj.project_root, &["add", "-A"], &[]);
    let disk_contents = render_engineering_scene(proj.scene_id, 30.0, 1.0, false);
    fs::write(&proj.scene_path, &disk_contents).unwrap();

    // Excluded local cache artifact must not count as untracked.
    let excluded = proj.project_root.join(".usdhub/cache/transient-probe.tmp");
    fs::create_dir_all(excluded.parent().unwrap()).unwrap();
    fs::write(&excluded, b"ignored").unwrap();

    // Attach unsaved in-memory live snapshot on the same Pump_01 (flow=40, translate=(2,0,0)).
    let live_bytes = render_engineering_scene(proj.scene_id, 40.0, 2.0, false).into_bytes();
    let authority = Arc::new(StaticLiveAuthority {
        summary: ProjectRuntimeLiveSummary {
            scene_id: proj.scene_id,
            live_revision: LiveRevision(7),
            has_unsaved_edits: true,
            root_layer_digest: *blake3::hash(&live_bytes).as_bytes(),
            root_layer: Some(live_bytes),
        },
    });
    let service = ProjectApplicationService::open_with_publication_coordinator(
        &proj.registry_path,
        ProjectPublicationCoordinator::with_runtime_authority(authority),
    )
    .expect("open service with live authority");

    let cancelled = AtomicBool::new(false);
    let graph = service
        .commit_graph(graph_req(proj.project_id, None, None, 10, 1), &cancelled)
        .expect("commit graph with live edits succeeds");
    let wt = graph
        .working_tree
        .as_ref()
        .expect("working tree row present");
    assert_eq!(wt.state, WorkingTreeState::DirtyAndUnsaved);
    assert!(wt.has_unsaved_edits);
    assert_eq!(
        (
            wt.staged_path_count,
            wt.unstaged_path_count,
            wt.untracked_path_count
        ),
        (1, 1, 0)
    );
    assert_eq!(wt.comparison_availability, ComparisonAvailability::Ready);
    assert_eq!(
        wt.comparison_summary.as_ref().unwrap().instances.modified,
        1
    );

    let comparison = service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Commit {
                    commit_id: head.clone(),
                },
                RevisionComparisonTarget::WorkingTree {
                    project_id: proj.project_id,
                    head_commit_id: Some(head),
                },
                2,
            ),
            &cancelled,
        )
        .expect("HEAD vs WorkingTree comparison succeeds");
    assert_eq!(comparison.result.summary.instances.modified, 1);
    assert_eq!(comparison.result.summary.instances.created, 0);
    assert_eq!(comparison.result.summary.instances.deleted, 0);
    let persistence = comparison.working_tree_persistence.as_ref().unwrap();
    assert_eq!(persistence.state, WorkingTreeState::DirtyAndUnsaved);
    assert!(persistence.has_unsaved_edits);
    assert_eq!(fs::read_to_string(&proj.scene_path).unwrap(), disk_contents);
}

#[test]
fn turso_derived_comparison_cache_hit_and_rebuild_on_delete_or_corruption() {
    let proj = create_test_project("Turso Cache Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();
    let c1 = git_commit_all(&proj.project_root, "Baseline pump", 1_700_001_000);
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 25.0, 1.0, false),
    )
    .unwrap();
    let c2 = git_commit_all(&proj.project_root, "Updated pump flow", 1_700_001_100);

    let cancelled = AtomicBool::new(false);
    let req = |generation| {
        compare_req(
            proj.project_id,
            RevisionComparisonTarget::Commit {
                commit_id: c1.clone(),
            },
            RevisionComparisonTarget::Commit {
                commit_id: c2.clone(),
            },
            generation,
        )
    };

    let first = proj
        .service
        .compare_revisions(req(1), &cancelled)
        .expect("first compare");
    let db_path = proj.project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    assert!(db_path.is_file(), "semantic Turso cache file should exist");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let row_count: i64 = runtime.block_on(async {
        let db = turso::Builder::new_local(&db_path.to_string_lossy())
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        let mut rows = conn
            .query("SELECT COUNT(*) FROM derived_comparisons", ())
            .await
            .unwrap();
        rows.next().await.unwrap().unwrap().get(0).unwrap()
    });
    assert!(row_count >= 1, "expected cached derived_comparisons row");

    let second = proj
        .service
        .compare_revisions(req(2), &cancelled)
        .expect("cached compare");
    assert_eq!(
        (&second.comparison_id, &second.result),
        (&first.comparison_id, &first.result)
    );

    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = db_path.as_os_str().to_os_string();
        candidate.push(suffix);
        let _ = fs::remove_file(PathBuf::from(candidate));
    }
    let after_delete = proj
        .service
        .compare_revisions(req(3), &cancelled)
        .expect("rebuild compare");
    assert_eq!(
        (&after_delete.comparison_id, &after_delete.result),
        (&first.comparison_id, &first.result)
    );
    assert!(db_path.is_file());

    fs::write(&db_path, b"corrupted turso database payload").unwrap();
    let after_corrupt = proj
        .service
        .compare_revisions(req(4), &cancelled)
        .expect("repair compare");
    assert_eq!(
        (&after_corrupt.comparison_id, &after_corrupt.result),
        (&first.comparison_id, &first.result)
    );
}

#[test]
fn cancellation_stale_working_tree_head_and_conflicted_index() {
    let proj = create_test_project("Guards Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();
    fs::write(proj.project_root.join("notes.txt"), "base\n").unwrap();
    let c1 = git_commit_all(&proj.project_root, "Base commit", 1_700_002_000);

    let main_branch = run_git(
        &proj.project_root,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        &[],
    );
    run_git(
        &proj.project_root,
        &["checkout", "-b", "conflict-side"],
        &[],
    );
    fs::write(proj.project_root.join("notes.txt"), "side change\n").unwrap();
    git_commit_all(&proj.project_root, "Side change", 1_700_002_100);

    run_git(&proj.project_root, &["checkout", &main_branch], &[]);
    fs::write(proj.project_root.join("notes.txt"), "main change\n").unwrap();
    let c2 = git_commit_all(&proj.project_root, "Main change", 1_700_002_200);

    let cancelled_true = AtomicBool::new(true);
    assert_eq!(
        proj.service.commit_graph(
            graph_req(proj.project_id, None, None, 10, 1),
            &cancelled_true
        ),
        Err(CommitHistoryError::Cancelled)
    );
    assert_eq!(
        proj.service.compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Commit {
                    commit_id: c1.clone()
                },
                RevisionComparisonTarget::Commit {
                    commit_id: c2.clone()
                },
                2,
            ),
            &cancelled_true,
        ),
        Err(CommitHistoryError::Cancelled)
    );

    let cancelled_false = AtomicBool::new(false);
    let root_text = proj.project_root.to_string_lossy().into_owned();
    let stale_err = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Commit {
                    commit_id: c1.clone(),
                },
                RevisionComparisonTarget::WorkingTree {
                    project_id: proj.project_id,
                    head_commit_id: Some(c1),
                },
                3,
            ),
            &cancelled_false,
        )
        .expect_err("stale working tree head must fail closed");
    match stale_err {
        CommitHistoryError::Unavailable(reason) => assert!(!reason.contains(&root_text)),
        other => panic!("expected Unavailable for stale HEAD, got {other:?}"),
    }

    let stale_unborn_err = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Empty,
                RevisionComparisonTarget::WorkingTree {
                    project_id: proj.project_id,
                    head_commit_id: None,
                },
                30,
            ),
            &cancelled_false,
        )
        .expect_err("stale unborn working tree target must fail closed once HEAD exists");
    match stale_unborn_err {
        CommitHistoryError::Unavailable(reason) => assert!(!reason.contains(&root_text)),
        other => panic!("expected Unavailable for stale unborn HEAD, got {other:?}"),
    }

    let merge_output = Command::new("git")
        .current_dir(&proj.project_root)
        .args([
            "-c",
            "user.name=Test Engineer",
            "-c",
            "user.email=test@example.com",
            "merge",
            "conflict-side",
        ])
        .output()
        .expect("spawn git merge");
    assert!(
        !merge_output.status.success(),
        "expected git merge conflict"
    );

    let graph = proj
        .service
        .commit_graph(
            graph_req(proj.project_id, None, None, 10, 4),
            &cancelled_false,
        )
        .expect("commit graph succeeds while conflicted");
    let wt = graph.working_tree.as_ref().unwrap();
    assert_eq!(wt.state, WorkingTreeState::Conflicted);
    assert!(wt.comparison_summary.is_none());
    assert!(matches!(
        wt.comparison_availability,
        ComparisonAvailability::Unavailable { .. }
    ));

    let conflict_cmp = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Commit {
                    commit_id: c2.clone(),
                },
                RevisionComparisonTarget::WorkingTree {
                    project_id: proj.project_id,
                    head_commit_id: Some(c2),
                },
                5,
            ),
            &cancelled_false,
        )
        .expect_err("conflicted working tree compare must fail closed");
    assert!(matches!(conflict_cmp, CommitHistoryError::Unavailable(_)));
}

#[test]
fn corrupt_or_missing_historical_scene_fails_closed_without_leaking_paths() {
    let proj = create_test_project("Corrupt History Project");
    let root_text = proj.project_root.to_string_lossy().into_owned();
    let valid_scene = render_engineering_scene(proj.scene_id, 10.0, 1.0, false);

    fs::write(&proj.scene_path, &valid_scene).unwrap();
    let c1 = git_commit_all(&proj.project_root, "Valid scene", 1_700_003_000);

    fs::write(
        &proj.scene_path,
        "#usda 1.0\ndef Xform \"Broken\" {{{ not valid",
    )
    .unwrap();
    let c2 = git_commit_all(&proj.project_root, "Corrupt scene", 1_700_003_100);

    fs::remove_file(&proj.scene_path).unwrap();
    let c3 = git_commit_all(&proj.project_root, "Missing scene", 1_700_003_200);

    fs::write(&proj.scene_path, &valid_scene).unwrap();
    let c4 = git_commit_all(&proj.project_root, "Restored valid scene", 1_700_003_300);

    let cancelled = AtomicBool::new(false);
    for (idx, broken_target) in [&c2, &c3].into_iter().enumerate() {
        let err = proj
            .service
            .compare_revisions(
                compare_req(
                    proj.project_id,
                    RevisionComparisonTarget::Commit {
                        commit_id: c1.clone(),
                    },
                    RevisionComparisonTarget::Commit {
                        commit_id: broken_target.clone(),
                    },
                    (idx + 1) as u64,
                ),
                &cancelled,
            )
            .expect_err("broken historical scene must fail closed");
        match err {
            CommitHistoryError::Unavailable(reason) => assert!(!reason.contains(&root_text)),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    let graph = proj
        .service
        .commit_graph(graph_req(proj.project_id, None, None, 10, 3), &cancelled)
        .expect("commit graph succeeds despite broken commits");
    let entry_c1 = graph
        .entries
        .iter()
        .find(|entry| entry.commit_id == c1)
        .unwrap();
    assert_eq!(
        entry_c1.comparison_availability,
        ComparisonAvailability::Ready
    );
    assert!(entry_c1.comparison_summary.is_some());

    for broken_id in [&c2, &c3, &c4] {
        let entry = graph
            .entries
            .iter()
            .find(|entry| entry.commit_id == *broken_id)
            .unwrap();
        assert!(entry.comparison_summary.is_none());
        match &entry.comparison_availability {
            ComparisonAvailability::Unavailable { reason } => assert!(!reason.contains(&root_text)),
            other => panic!("expected Unavailable for {broken_id}, got {other:?}"),
        }
    }
}

#[test]
fn unborn_branch_and_nested_tokio_runtime_are_handled_safely() {
    let proj = create_test_project("Unborn And Tokio Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();

    let current_branch = run_git(
        &proj.project_root,
        &["symbolic-ref", "--short", "HEAD"],
        &[],
    );
    let cancelled = AtomicBool::new(false);

    let unborn = proj
        .service
        .commit_graph(
            graph_req(proj.project_id, Some(current_branch), None, 0, 1),
            &cancelled,
        )
        .expect("unborn branch commit graph succeeds");
    assert!(unborn.entries.is_empty() && unborn.head_commit_id.is_none());
    let wt = unborn
        .working_tree
        .as_ref()
        .expect("working tree row present");
    assert_eq!(wt.comparison_availability, ComparisonAvailability::Ready);
    assert_eq!(wt.comparison_summary.as_ref().unwrap().instances.created, 1);

    let db_path = proj.project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = db_path.as_os_str().to_os_string();
        candidate.push(suffix);
        let _ = fs::remove_file(PathBuf::from(candidate));
    }
    assert!(!db_path.exists());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let response = runtime
        .block_on(async {
            proj.service.compare_revisions(
                compare_req(
                    proj.project_id,
                    RevisionComparisonTarget::Empty,
                    RevisionComparisonTarget::WorkingTree {
                        project_id: proj.project_id,
                        head_commit_id: None,
                    },
                    2,
                ),
                &cancelled,
            )
        })
        .expect("nested tokio comparison succeeds without panic");
    assert_eq!(response.result.summary.instances.created, 1);

    assert!(
        db_path.is_file(),
        "nested tokio comparison must populate semantic Turso cache"
    );
    let cmp_count: i64 = runtime.block_on(async {
        let db = turso::Builder::new_local(&db_path.to_string_lossy())
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        let mut rows = conn
            .query("SELECT COUNT(*) FROM derived_comparisons", ())
            .await
            .unwrap();
        rows.next().await.unwrap().unwrap().get(0).unwrap()
    });
    assert!(
        cmp_count >= 1,
        "expected nested tokio comparison cached in Turso"
    );
}

#[test]
fn spawn_blocking_populates_and_reuses_turso_derived_cache() {
    let proj = create_test_project("Spawn Blocking Turso Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();
    let c1 = git_commit_all(&proj.project_root, "Baseline pump", 1_700_005_000);
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 25.0, 1.0, false),
    )
    .unwrap();
    let c2 = git_commit_all(&proj.project_root, "Updated pump flow", 1_700_005_100);

    let registry_path = proj.registry_path.clone();
    let project_id = proj.project_id;
    let c1_clone = c1.clone();
    let c2_clone = c2.clone();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("create multi-thread tokio runtime");

    let first = runtime.block_on(async {
        tokio::task::spawn_blocking(move || {
            let service = ProjectApplicationService::open(&registry_path).unwrap();
            let cancelled = AtomicBool::new(false);
            let graph = service
                .commit_graph(graph_req(project_id, None, None, 10, 1), &cancelled)
                .expect("spawn_blocking commit_graph succeeds");
            assert_eq!(graph.entries.len(), 2);
            service
                .compare_revisions(
                    compare_req(
                        project_id,
                        RevisionComparisonTarget::Commit {
                            commit_id: c1_clone,
                        },
                        RevisionComparisonTarget::Commit {
                            commit_id: c2_clone,
                        },
                        2,
                    ),
                    &cancelled,
                )
                .expect("spawn_blocking compare_revisions succeeds")
        })
        .await
        .expect("spawn_blocking join")
    });

    let db_path = proj.project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    assert!(
        db_path.is_file(),
        "spawn_blocking must create semantic Turso cache file"
    );
    let (indices_count, comparisons_count): (i64, i64) = runtime.block_on(async {
        let db = turso::Builder::new_local(&db_path.to_string_lossy())
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        let mut idx_rows = conn
            .query("SELECT COUNT(*) FROM derived_indices", ())
            .await
            .unwrap();
        let idx_count: i64 = idx_rows.next().await.unwrap().unwrap().get(0).unwrap();
        let mut cmp_rows = conn
            .query("SELECT COUNT(*) FROM derived_comparisons", ())
            .await
            .unwrap();
        let cmp_count: i64 = cmp_rows.next().await.unwrap().unwrap().get(0).unwrap();
        (idx_count, cmp_count)
    });
    assert!(
        indices_count >= 2,
        "expected cached derived_indices rows from spawn_blocking, got {indices_count}"
    );
    assert!(
        comparisons_count >= 1,
        "expected cached derived_comparisons row from spawn_blocking, got {comparisons_count}"
    );

    // Second call inside spawn_blocking (and after corruption) must return identical result.
    fs::write(&db_path, b"corrupted turso db inside spawn_blocking").unwrap();
    let registry_path2 = proj.registry_path.clone();
    let second = runtime.block_on(async {
        tokio::task::spawn_blocking(move || {
            let service = ProjectApplicationService::open(&registry_path2).unwrap();
            let cancelled = AtomicBool::new(false);
            service
                .compare_revisions(
                    compare_req(
                        project_id,
                        RevisionComparisonTarget::Commit { commit_id: c1 },
                        RevisionComparisonTarget::Commit { commit_id: c2 },
                        3,
                    ),
                    &cancelled,
                )
                .expect("spawn_blocking compare after corruption succeeds")
        })
        .await
        .expect("spawn_blocking join")
    });
    assert_eq!(second.comparison_id, first.comparison_id);
    assert_eq!(second.result, first.result);
}

#[test]
fn commit_graph_all_branches_includes_unmerged_sibling_while_branch_filter_scopes() {
    let proj = create_test_project("Sibling Branch DAG Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .unwrap();
    let c1 = git_commit_all(&proj.project_root, "Base commit", 1_700_006_000);
    let main_branch = run_git(
        &proj.project_root,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        &[],
    );

    run_git(
        &proj.project_root,
        &["checkout", "-b", "feature/unmerged"],
        &[],
    );
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, true),
    )
    .unwrap();
    let c_unmerged = git_commit_all(&proj.project_root, "Unmerged valve commit", 1_700_006_100);

    run_git(&proj.project_root, &["checkout", &main_branch], &[]);
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 20.0, 1.0, false),
    )
    .unwrap();
    let c_main = git_commit_all(&proj.project_root, "Main flow commit", 1_700_006_200);

    let cancelled = AtomicBool::new(false);
    let all_branches = proj
        .service
        .commit_graph(graph_req(proj.project_id, None, None, 20, 1), &cancelled)
        .expect("all-branches commit graph succeeds");
    let all_ids: HashSet<_> = all_branches
        .entries
        .iter()
        .map(|entry| entry.commit_id.as_str())
        .collect();
    assert!(all_ids.contains(c_unmerged.as_str()));
    assert!(all_ids.contains(c_main.as_str()));
    assert!(all_ids.contains(c1.as_str()));

    let main_only = proj
        .service
        .commit_graph(
            graph_req(proj.project_id, Some(main_branch), None, 20, 2),
            &cancelled,
        )
        .expect("main-filtered commit graph succeeds");
    let main_ids: HashSet<_> = main_only
        .entries
        .iter()
        .map(|entry| entry.commit_id.as_str())
        .collect();
    assert!(main_ids.contains(c_main.as_str()));
    assert!(main_ids.contains(c1.as_str()));
    assert!(
        !main_ids.contains(c_unmerged.as_str()),
        "branch-scoped query must exclude unmerged sibling branch commits"
    );
}

#[test]
fn large_unborn_project_skips_eager_working_tree_summary_but_allows_on_demand_compare() {
    let proj = create_test_project("Large Unborn Project");
    fs::write(
        &proj.scene_path,
        render_engineering_scene(proj.scene_id, 10.0, 1.0, false),
    )
    .expect("write small root scene");

    // Excluded cache/git directories exceeding 16 MiB must NOT suppress small unborn summaries.
    let cache_dir = proj.project_root.join(".usdhub").join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    let ignored_blob = cache_dir.join("ignored_cache_blob.usdc");
    fs::write(&ignored_blob, vec![0u8; 16 * 1024 * 1024 + 128]).expect("write ignored cache blob");

    let cancelled = AtomicBool::new(false);
    let small_unborn = proj
        .service
        .commit_graph(graph_req(proj.project_id, None, None, 0, 1), &cancelled)
        .expect("small unborn commit graph succeeds");
    let small_wt = small_unborn
        .working_tree
        .as_ref()
        .expect("working tree row present");
    assert_eq!(
        small_wt.comparison_availability,
        ComparisonAvailability::Ready,
        "files under .usdhub must not trip the unborn authored-USD size guard"
    );
    assert_eq!(
        small_wt
            .comparison_summary
            .as_ref()
            .expect("small unborn summary present")
            .instances
            .created,
        1
    );

    // Add > 16 MiB of authored USD under imports/models/ to simulate a large unborn project.
    let imports_dir = proj.project_root.join("imports").join("models");
    fs::create_dir_all(&imports_dir).expect("create imports dir");
    let large_asset = imports_dir.join("bulk_model.usdc");
    fs::write(&large_asset, vec![0u8; 16 * 1024 * 1024 + 128]).expect("write large authored asset");

    let large_unborn = proj
        .service
        .commit_graph(graph_req(proj.project_id, None, None, 0, 2), &cancelled)
        .expect("large unborn commit graph succeeds without eager comparison");
    assert!(large_unborn.entries.is_empty() && large_unborn.head_commit_id.is_none());
    let large_wt = large_unborn
        .working_tree
        .as_ref()
        .expect("working tree row present for large unborn project");
    assert!(
        large_wt.comparison_summary.is_none(),
        "large unborn project must skip eager working-tree summary"
    );
    assert!(
        matches!(
            &large_wt.comparison_availability,
            ComparisonAvailability::Unavailable { reason }
                if reason.contains("Initial commit required")
        ),
        "expected Unavailable with initial-commit reason, got {:?}",
        large_wt.comparison_availability
    );

    // Explicit on-demand comparison remains fully functional for large unborn projects.
    let on_demand = proj
        .service
        .compare_revisions(
            compare_req(
                proj.project_id,
                RevisionComparisonTarget::Empty,
                RevisionComparisonTarget::WorkingTree {
                    project_id: proj.project_id,
                    head_commit_id: None,
                },
                3,
            ),
            &cancelled,
        )
        .expect("on-demand compare_revisions succeeds for large unborn project");
    assert_eq!(on_demand.result.summary.instances.created, 1);

    // Once committed, HEAD is no longer unborn and committed-history DAG summaries stay Ready.
    let _c1 = git_commit_all(&proj.project_root, "Initial large import", 1_700_007_000);
    let committed = proj
        .service
        .commit_graph(graph_req(proj.project_id, None, None, 10, 4), &cancelled)
        .expect("committed graph succeeds");
    assert_eq!(committed.entries.len(), 1);
    assert_eq!(
        committed.entries[0].comparison_availability,
        ComparisonAvailability::Ready
    );
    assert_eq!(
        committed
            .working_tree
            .as_ref()
            .expect("committed working tree row present")
            .comparison_availability,
        ComparisonAvailability::Ready
    );
}
