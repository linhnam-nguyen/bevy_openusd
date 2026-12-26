//! Characterization tests for Project Tree file ownership, shared-model
//! dependency closures, and current Git commit scoping behavior.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use openusd::sdf;
use openusd::usd::Stage;
use project_protocol::{ProjectCommitRequest, ProjectCommitTarget, ProjectWriteTarget};
use project_support::run_git;
use tempfile::TempDir;
use usd_git::{CommitRequest, GitRepository, Repository, RevisionId, RevisionSpec};
use usd_project::{
    ModelId, ModelManifestEntry, ModelSourceKind, PROJECT_MANIFEST_SCHEMA_VERSION, ProjectId,
    ProjectManifestError, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, StorageKey,
};
use usdview::project::service::ProjectApplicationService;

const EXCLUDED_LOCAL_PREFIXES: [&str; 5] = [
    ".git",
    ".usdhub/cache",
    ".usdhub/recovery",
    ".usdhub/links",
    ".usdhub/.transactions",
];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum TreeNode {
    Scene(SceneId),
    Model(ModelId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CommitScopeDecision {
    Direct {
        files: BTreeSet<PathBuf>,
    },
    RequiresScopeApproval {
        owned_files: BTreeSet<PathBuf>,
        shared_or_expanded_files: BTreeSet<PathBuf>,
        affected_nodes: BTreeSet<TreeNode>,
    },
    ConflictNonSeparableFile {
        conflicting_files: BTreeSet<PathBuf>,
    },
}

struct OwnershipGraph {
    owned_by_node: BTreeMap<TreeNode, BTreeSet<PathBuf>>,
    closure_by_node: BTreeMap<TreeNode, BTreeSet<PathBuf>>,
    consumers_by_file: BTreeMap<PathBuf, BTreeSet<TreeNode>>,
}

impl OwnershipGraph {
    fn from_manifest_and_references(
        manifest: &ProjectManifestV1,
        scene_model_refs: &BTreeMap<SceneId, Vec<ModelId>>,
        scene_child_refs: &BTreeMap<SceneId, Vec<SceneId>>,
    ) -> Self {
        let validated = manifest
            .validate_and_index()
            .expect("manifest must validate before building ownership graph");

        let mut owned_by_node: BTreeMap<TreeNode, BTreeSet<PathBuf>> = BTreeMap::new();
        for scene in validated.scenes() {
            let scene_file = if validated.raw().root == ProjectRoot::Scene(scene.id) {
                PathBuf::from(format!("{}.usda", scene.storage_key.as_str()))
            } else {
                PathBuf::from(format!("scenes/{}.usda", scene.storage_key.as_str()))
            };
            owned_by_node
                .entry(TreeNode::Scene(scene.id))
                .or_default()
                .insert(scene_file);
        }

        for model in validated.models() {
            let entry = owned_by_node.entry(TreeNode::Model(model.id)).or_default();
            entry.insert(PathBuf::from(format!(
                "models/{}/model.usda",
                model.storage_key.as_str()
            )));
            entry.insert(PathBuf::from(format!(
                "imports/models/{}/model.usda",
                model.id
            )));
        }

        let mut closure_by_node: BTreeMap<TreeNode, BTreeSet<PathBuf>> = BTreeMap::new();
        for (&node, files) in &owned_by_node {
            let mut closure = files.clone();
            if let TreeNode::Scene(scene_id) = node {
                let mut stack = vec![scene_id];
                let mut visited_scenes = BTreeSet::from([scene_id]);
                while let Some(current) = stack.pop() {
                    if let Some(children) = scene_child_refs.get(&current) {
                        for &child in children {
                            if visited_scenes.insert(child) {
                                stack.push(child);
                                if let Some(child_files) =
                                    owned_by_node.get(&TreeNode::Scene(child))
                                {
                                    closure.extend(child_files.iter().cloned());
                                }
                            }
                        }
                    }
                    if let Some(models) = scene_model_refs.get(&current) {
                        for &model_id in models {
                            if let Some(model_files) = owned_by_node.get(&TreeNode::Model(model_id))
                            {
                                closure.extend(model_files.iter().cloned());
                            }
                        }
                    }
                }
            }
            closure_by_node.insert(node, closure);
        }

        let mut consumers_by_file: BTreeMap<PathBuf, BTreeSet<TreeNode>> = BTreeMap::new();
        for (&node, closure) in &closure_by_node {
            for path in closure {
                consumers_by_file
                    .entry(path.clone())
                    .or_default()
                    .insert(node);
            }
        }

        Self {
            owned_by_node,
            closure_by_node,
            consumers_by_file,
        }
    }

    fn evaluate_commit_scope(
        &self,
        selected: TreeNode,
        dirty_files: &BTreeSet<PathBuf>,
        mixed_edit_files: &BTreeSet<PathBuf>,
    ) -> CommitScopeDecision {
        let owned = self
            .owned_by_node
            .get(&selected)
            .cloned()
            .unwrap_or_default();
        let closure = self
            .closure_by_node
            .get(&selected)
            .cloned()
            .unwrap_or_default();

        let dirty_in_closure: BTreeSet<PathBuf> = dirty_files
            .iter()
            .filter(|path| !is_excluded_local_path(path))
            .filter(|path| closure.contains(*path))
            .cloned()
            .collect();

        let conflicting: BTreeSet<PathBuf> = dirty_in_closure
            .intersection(mixed_edit_files)
            .cloned()
            .collect();
        if !conflicting.is_empty() {
            return CommitScopeDecision::ConflictNonSeparableFile {
                conflicting_files: conflicting,
            };
        }

        let mut owned_dirty = BTreeSet::new();
        let mut expanded_dirty = BTreeSet::new();
        let mut affected_nodes = BTreeSet::new();

        for path in dirty_in_closure {
            let consumers = self.consumers_by_file.get(&path);
            let model_shared_with_scenes = matches!(selected, TreeNode::Model(_))
                && consumers.is_some_and(|nodes| {
                    nodes.iter().any(|node| matches!(node, TreeNode::Scene(_)))
                });

            if owned.contains(&path) && !model_shared_with_scenes {
                owned_dirty.insert(path);
            } else {
                if let Some(nodes) = consumers {
                    for &node in nodes {
                        if node != selected {
                            affected_nodes.insert(node);
                        }
                    }
                }
                expanded_dirty.insert(path);
            }
        }

        if expanded_dirty.is_empty() {
            CommitScopeDecision::Direct { files: owned_dirty }
        } else {
            CommitScopeDecision::RequiresScopeApproval {
                owned_files: owned_dirty,
                shared_or_expanded_files: expanded_dirty,
                affected_nodes,
            }
        }
    }
}

fn is_excluded_local_path(relative: &Path) -> bool {
    EXCLUDED_LOCAL_PREFIXES
        .iter()
        .any(|prefix| relative == Path::new(prefix) || relative.starts_with(Path::new(prefix)))
}

fn configure_git_identity(repository_root: &Path) {
    run_git(repository_root, &["config", "user.name", "USDHub Audit"]);
    run_git(
        repository_root,
        &["config", "user.email", "audit@usdhub.invalid"],
    );
}

fn read_manifest_from_disk(project_root: &Path) -> ProjectManifestV1 {
    let manifest_bytes =
        fs::read(project_root.join("project.json")).expect("read canonical project.json");
    serde_json::from_slice(&manifest_bytes).expect("parse canonical project.json")
}

fn scene_file_for_id(project_root: &Path, scene_id: SceneId) -> PathBuf {
    let manifest = read_manifest_from_disk(project_root);
    let validated = manifest
        .validate_and_index()
        .expect("project manifest must validate");
    let entry = validated
        .scene(scene_id)
        .expect("requested scene must exist in manifest");
    if validated.raw().root == ProjectRoot::Scene(scene_id) {
        project_root.join(format!("{}.usda", entry.storage_key.as_str()))
    } else {
        project_root
            .join("scenes")
            .join(format!("{}.usda", entry.storage_key.as_str()))
    }
}

fn add_scene_prim_marker(project_root: &Path, scene_id: SceneId, marker_name: &str) {
    let scene_path = scene_file_for_id(project_root, scene_id);
    let temp_path = scene_path.with_file_name(format!(".{scene_id}.{marker_name}.tmp.usda"));
    {
        let stage = Stage::open(scene_path.to_string_lossy().as_ref())
            .expect("open canonical scene layer for marker edit");
        stage
            .define_prim(format!("/SceneRoot/{marker_name}").as_str())
            .expect("define marker prim in scene layer")
            .set_type_name("Xform")
            .expect("set marker prim type");
        stage
            .root_layer()
            .export(temp_path.to_string_lossy().as_ref())
            .expect("export updated scene layer");
    }
    fs::rename(&temp_path, &scene_path).expect("replace canonical scene layer atomically");
}

fn create_git_fixture_repo() -> TempDir {
    let directory = tempfile::tempdir().expect("create temporary Git repository directory");
    run_git(directory.path(), &["init", "-b", "main"]);
    configure_git_identity(directory.path());
    directory
}

#[test]
fn manifest_validates_storage_keys_cross_table_uniqueness_and_canonical_order() {
    assert_eq!(
        PROJECT_MANIFEST_SCHEMA_VERSION, 3,
        "manifest schema version must match canonical storage v3 contract"
    );

    for invalid_key in ["", ".", "..", "a/b", "a\\b", "a\0b", "C:drive"] {
        assert!(
            matches!(
                StorageKey::new(invalid_key),
                Err(ProjectManifestError::InvalidStorageKey { .. })
            ),
            "unsafe storage key {invalid_key:?} must be rejected"
        );
    }

    let project_id = ProjectId::new_v4();
    let scene_a = SceneId::new_v4();
    let scene_b = SceneId::new_v4();
    let model_m = ModelId::new_v4();

    // Duplicate storage key across scenes and models combined must fail validation.
    let colliding = ProjectManifestV1::new(
        project_id,
        "Ownership Audit Project",
        ProjectRoot::Scene(scene_a),
        vec![SceneManifestEntry {
            id: scene_a,
            storage_key: StorageKey::new("SharedKey").expect("valid storage key"),
            display_name: "Root Scene".to_owned(),
        }],
        vec![ModelManifestEntry {
            id: model_m,
            source_kind: ModelSourceKind::Usd,
            storage_key: StorageKey::new("SharedKey").expect("valid storage key"),
            display_name: "Pump Model".to_owned(),
            engineering_profile: None,
            source_baseline: None,
        }],
    );
    assert_eq!(
        colliding.validate(),
        Err(ProjectManifestError::DuplicateStorageKey {
            value: "SharedKey".to_owned(),
        }),
        "Scene and Model entries must share one collision-free StorageKey namespace"
    );

    // Missing root scene must fail validation.
    let missing_root = ProjectManifestV1::new(
        project_id,
        "Ownership Audit Project",
        ProjectRoot::Scene(scene_b),
        vec![SceneManifestEntry {
            id: scene_a,
            storage_key: StorageKey::new("RootScene").expect("valid storage key"),
            display_name: "Root Scene".to_owned(),
        }],
        Vec::new(),
    );
    assert_eq!(
        missing_root.validate(),
        Err(ProjectManifestError::MissingRootScene { id: scene_b }),
        "manifest root SceneId must reference a registered Scene"
    );

    // Canonicalization sorts scenes and models deterministically by UUID.
    let (low_scene, high_scene) = if scene_a < scene_b {
        (scene_a, scene_b)
    } else {
        (scene_b, scene_a)
    };
    let unordered = ProjectManifestV1::new(
        project_id,
        "Ownership Audit Project",
        ProjectRoot::Scene(low_scene),
        vec![
            SceneManifestEntry {
                id: high_scene,
                storage_key: StorageKey::new("SceneHigh").expect("valid storage key"),
                display_name: "Scene High".to_owned(),
            },
            SceneManifestEntry {
                id: low_scene,
                storage_key: StorageKey::new("SceneLow").expect("valid storage key"),
                display_name: "Scene Low".to_owned(),
            },
        ],
        vec![ModelManifestEntry {
            id: model_m,
            source_kind: ModelSourceKind::Usd,
            storage_key: StorageKey::new("SharedPump").expect("valid storage key"),
            display_name: "Shared Pump".to_owned(),
            engineering_profile: None,
            source_baseline: None,
        }],
    );
    let canonical = unordered.canonicalized();
    assert_eq!(
        canonical
            .scenes
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec![low_scene, high_scene],
        "canonicalized manifest must order scenes deterministically by SceneId"
    );
    assert!(
        canonical.validate_and_index().is_ok(),
        "canonicalized manifest must pass validation and index construction"
    );
}

#[test]
fn shared_model_multi_scene_ownership_separates_scene_layers_and_flags_shared_conflicts() {
    let workspace = tempfile::tempdir().expect("create temporary project layout");
    let root = workspace.path();

    let project_id = ProjectId::new_v4();
    let root_scene_id = SceneId::new_v4();
    let scene_a_id = SceneId::new_v4();
    let scene_b_id = SceneId::new_v4();
    let shared_model_id = ModelId::new_v4();
    let local_model_id = ModelId::new_v4();

    let manifest = ProjectManifestV1::new(
        project_id,
        "SharedModelAudit",
        ProjectRoot::Scene(root_scene_id),
        vec![
            SceneManifestEntry {
                id: root_scene_id,
                storage_key: StorageKey::new("SharedModelAudit").expect("valid key"),
                display_name: "SharedModelAudit".to_owned(),
            },
            SceneManifestEntry {
                id: scene_a_id,
                storage_key: StorageKey::new("SceneA").expect("valid key"),
                display_name: "Scene A".to_owned(),
            },
            SceneManifestEntry {
                id: scene_b_id,
                storage_key: StorageKey::new("SceneB").expect("valid key"),
                display_name: "Scene B".to_owned(),
            },
        ],
        vec![
            ModelManifestEntry {
                id: shared_model_id,
                source_kind: ModelSourceKind::Usd,
                storage_key: StorageKey::new("SharedPump").expect("valid key"),
                display_name: "Shared Pump".to_owned(),
                engineering_profile: None,
                source_baseline: None,
            },
            ModelManifestEntry {
                id: local_model_id,
                source_kind: ModelSourceKind::Usd,
                storage_key: StorageKey::new("LocalWall").expect("valid key"),
                display_name: "Local Wall".to_owned(),
                engineering_profile: None,
                source_baseline: None,
            },
        ],
    )
    .canonicalized();

    // Materialize the canonical Project Storage v2 layout on disk.
    fs::create_dir_all(root.join("scenes")).expect("create scenes directory");
    fs::create_dir_all(root.join("models/SharedPump")).expect("create SharedPump directory");
    fs::create_dir_all(root.join("models/LocalWall")).expect("create LocalWall directory");
    fs::create_dir_all(root.join(format!("imports/models/{shared_model_id}")))
        .expect("create shared model import directory");
    fs::create_dir_all(root.join(format!("imports/models/{local_model_id}")))
        .expect("create local model import directory");
    fs::create_dir_all(root.join(".usdhub/cache")).expect("create local cache directory");
    fs::create_dir_all(root.join(".usdhub/links")).expect("create local links directory");

    fs::write(
        root.join("project.json"),
        serde_json::to_vec_pretty(&manifest).expect("serialize project.json"),
    )
    .expect("write project.json");

    fs::write(
        root.join(format!("imports/models/{shared_model_id}/model.usda")),
        b"#usda 1.0\n(\n    defaultPrim = \"PumpAssembly\"\n)\ndef Xform \"PumpAssembly\" {\n    def Xform \"Impeller\" {}\n}\n",
    )
    .expect("write shared model import layer");

    fs::write(
        root.join("models/SharedPump/model.usda"),
        format!(
            "#usda 1.0\n(\n    defaultPrim = \"ModelRoot\"\n)\ndef Xform \"ModelRoot\" {{\n    def Xform \"Source\" (\n        prepend references = @../../imports/models/{shared_model_id}/model.usda@</PumpAssembly>\n    ) {{}}\n}}\n"
        ),
    )
    .expect("write shared model wrapper");

    fs::write(
        root.join(format!("imports/models/{local_model_id}/model.usda")),
        b"#usda 1.0\n(\n    defaultPrim = \"WallAssembly\"\n)\ndef Xform \"WallAssembly\" {\n    def Xform \"Panel\" {}\n}\n",
    )
    .expect("write local model import layer");

    fs::write(
        root.join("models/LocalWall/model.usda"),
        format!(
            "#usda 1.0\n(\n    defaultPrim = \"ModelRoot\"\n)\ndef Xform \"ModelRoot\" {{\n    def Xform \"Source\" (\n        prepend references = @../../imports/models/{local_model_id}/model.usda@</WallAssembly>\n    ) {{}}\n}}\n"
        ),
    )
    .expect("write local model wrapper");

    fs::write(
        root.join("scenes/SceneA.usda"),
        b"#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n)\ndef Xform \"SceneRoot\" {\n    def Xform \"Members\" {\n        def Xform \"SharedPumpPlacementA\" (\n            prepend references = @../models/SharedPump/model.usda@</ModelRoot>\n        ) {}\n        def Xform \"LocalWallPlacement\" (\n            prepend references = @../models/LocalWall/model.usda@</ModelRoot>\n        ) {}\n    }\n}\n",
    )
    .expect("write SceneA layer");

    fs::write(
        root.join("scenes/SceneB.usda"),
        b"#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n)\ndef Xform \"SceneRoot\" {\n    def Xform \"Members\" {\n        def Xform \"SharedPumpPlacementB\" (\n            prepend references = @../models/SharedPump/model.usda@</ModelRoot>\n        ) {}\n    }\n}\n",
    )
    .expect("write SceneB layer");

    fs::write(
        root.join("SharedModelAudit.usda"),
        b"#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n)\ndef Xform \"SceneRoot\" {\n    def Xform \"Members\" {\n        def Xform \"SceneAPlacement\" (\n            prepend references = @scenes/SceneA.usda@</SceneRoot>\n        ) {}\n        def Xform \"SceneBPlacement\" (\n            prepend references = @scenes/SceneB.usda@</SceneRoot>\n        ) {}\n    }\n}\n",
    )
    .expect("write root scene layer");

    // Confirm both Scene layers compose the shared Model through OpenUSD.
    let stage_a = Stage::open(
        root.join("scenes/SceneA.usda")
            .to_str()
            .expect("UTF-8 path for SceneA"),
    )
    .expect("open SceneA stage");
    assert!(
        stage_a
            .prim(sdf::path("/SceneRoot/Members/SharedPumpPlacementA/Source/Impeller").unwrap())
            .expect("resolve composed shared prim in SceneA")
            .is_valid()
            .expect("query composed shared prim validity in SceneA"),
        "SceneA must compose the shared Model's localized geometry"
    );

    let stage_b = Stage::open(
        root.join("scenes/SceneB.usda")
            .to_str()
            .expect("UTF-8 path for SceneB"),
    )
    .expect("open SceneB stage");
    assert!(
        stage_b
            .prim(sdf::path("/SceneRoot/Members/SharedPumpPlacementB/Source/Impeller").unwrap())
            .expect("resolve composed shared prim in SceneB")
            .is_valid()
            .expect("query composed shared prim validity in SceneB"),
        "SceneB must compose the same shared Model's localized geometry"
    );

    // Build ownership & dependency closure graph.
    let scene_model_refs = BTreeMap::from([
        (scene_a_id, vec![shared_model_id, local_model_id]),
        (scene_b_id, vec![shared_model_id]),
    ]);
    let scene_child_refs = BTreeMap::from([(root_scene_id, vec![scene_a_id, scene_b_id])]);
    let graph = OwnershipGraph::from_manifest_and_references(
        &manifest,
        &scene_model_refs,
        &scene_child_refs,
    );

    let shared_import_path = PathBuf::from(format!("imports/models/{shared_model_id}/model.usda"));
    let scene_a_path = PathBuf::from("scenes/SceneA.usda");
    let scene_b_path = PathBuf::from("scenes/SceneB.usda");

    // 1) Independent SceneA edit + ignored local cache/links files:
    //    SceneA is cleanly separable from SceneB without scope expansion.
    let dirty_scene_a_only = BTreeSet::from([
        scene_a_path.clone(),
        PathBuf::from(".usdhub/cache/semantic-snapshots.db"),
        PathBuf::from(format!(".usdhub/links/{scene_a_id}.json")),
    ]);
    let direct_decision = graph.evaluate_commit_scope(
        TreeNode::Scene(scene_a_id),
        &dirty_scene_a_only,
        &BTreeSet::new(),
    );
    assert_eq!(
        direct_decision,
        CommitScopeDecision::Direct {
            files: BTreeSet::from([scene_a_path.clone()]),
        },
        "exclusive SceneA edits must stay separable and ignore excluded .usdhub local state"
    );

    // 2) Dirty shared Model file while committing SceneA:
    //    Must require explicit scope approval citing SceneB and Root Scene as affected consumers.
    let dirty_with_shared_model = BTreeSet::from([
        scene_a_path.clone(),
        scene_b_path.clone(),
        shared_import_path.clone(),
    ]);
    let approval_decision = graph.evaluate_commit_scope(
        TreeNode::Scene(scene_a_id),
        &dirty_with_shared_model,
        &BTreeSet::new(),
    );
    assert_eq!(
        approval_decision,
        CommitScopeDecision::RequiresScopeApproval {
            owned_files: BTreeSet::from([scene_a_path.clone()]),
            shared_or_expanded_files: BTreeSet::from([shared_import_path.clone()]),
            affected_nodes: BTreeSet::from([
                TreeNode::Scene(root_scene_id),
                TreeNode::Scene(scene_b_id),
                TreeNode::Model(shared_model_id),
            ]),
        },
        "dirty shared Model must surface scope expansion across all referencing Scenes instead of silently staging"
    );

    // 3) Mixed non-separable edits inside one shared file:
    //    Must reject as a scope conflict rather than authorizing per-instance staging.
    let mixed_conflict = graph.evaluate_commit_scope(
        TreeNode::Scene(scene_a_id),
        &dirty_with_shared_model,
        &BTreeSet::from([shared_import_path.clone()]),
    );
    assert_eq!(
        mixed_conflict,
        CommitScopeDecision::ConflictNonSeparableFile {
            conflicting_files: BTreeSet::from([shared_import_path.clone()]),
        },
        "non-separable edits inside a shared file must be rejected as a scope conflict"
    );

    // 4) Committing the shared Model directly must still surface all referencing Scenes.
    let model_decision = graph.evaluate_commit_scope(
        TreeNode::Model(shared_model_id),
        &BTreeSet::from([shared_import_path.clone()]),
        &BTreeSet::new(),
    );
    assert_eq!(
        model_decision,
        CommitScopeDecision::RequiresScopeApproval {
            owned_files: BTreeSet::new(),
            shared_or_expanded_files: BTreeSet::from([shared_import_path]),
            affected_nodes: BTreeSet::from([
                TreeNode::Scene(root_scene_id),
                TreeNode::Scene(scene_a_id),
                TreeNode::Scene(scene_b_id),
            ]),
        },
        "modifying a shared Model directly must report every referencing Scene for scope approval"
    );
}

#[test]
fn git_repository_create_commit_characterizes_whole_index_rewrite_and_git_dir_exclusion() {
    let repo_dir = create_git_fixture_repo();
    let root = repo_dir.path();

    fs::create_dir_all(root.join("scenes")).expect("create scenes directory");
    fs::write(root.join("project.json"), b"{\"name\":\"Audit\"}\n").expect("write project.json");
    fs::write(
        root.join("scenes/scene_a.usda"),
        b"#usda 1.0\ndef Xform \"SceneA_V1\" {}\n",
    )
    .expect("write scene_a v1");
    fs::write(
        root.join("scenes/scene_b.usda"),
        b"#usda 1.0\ndef Xform \"SceneB_V1\" {}\n",
    )
    .expect("write scene_b v1");
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial baseline"]);

    let mut repository = Repository::open(root).expect("open temporary Git repository");
    let base_revision = repository
        .resolve_revision(&RevisionSpec::from("HEAD"))
        .expect("resolve baseline HEAD");

    // Pre-stage an unrelated file in .git/index before calling create_commit.
    fs::write(
        root.join("scenes/unrelated_staged.usda"),
        b"#usda 1.0\ndef Xform \"UnrelatedStaged\" {}\n",
    )
    .expect("write unrelated staged file");
    run_git(root, &["add", "scenes/unrelated_staged.usda"]);
    let staged_before =
        String::from_utf8(run_git(root, &["diff", "--cached", "--name-only"]).stdout)
            .expect("UTF-8 git diff --cached output");
    assert_eq!(
        staged_before.trim(),
        "scenes/unrelated_staged.usda",
        "precondition: unrelated file must be staged in .git/index before create_commit"
    );

    // Stage a HEAD-materialized tree with only scene_a.usda modified plus a nested .git dir
    // to verify .git exclusion in write_source_tree.
    let staging = tempfile::tempdir().expect("create staging directory");
    repository
        .materialize_revision(base_revision.id(), staging.path())
        .expect("materialize HEAD into staging directory");
    fs::write(
        staging.path().join("scenes/scene_a.usda"),
        b"#usda 1.0\ndef Xform \"SceneA_V2\" {}\n",
    )
    .expect("overlay updated scene_a in staging directory");
    fs::create_dir_all(staging.path().join(".git")).expect("create dummy .git in staging");
    fs::write(staging.path().join(".git/HEAD"), b"ref: refs/heads/fake\n")
        .expect("write dummy .git/HEAD in staging");

    let new_revision = repository
        .create_commit(CommitRequest::new("update scene A only", staging.path()))
        .expect("create commit from staged tree");

    // 1) Only scenes/scene_a.usda changed between base and new commit; .git was excluded.
    let changed = repository
        .changed_paths_between(base_revision.id(), &new_revision)
        .expect("compute changed paths between commits");
    assert_eq!(
        changed,
        vec![PathBuf::from("scenes/scene_a.usda")],
        "commit tree must contain only the overlaid scene_a.usda delta"
    );

    // 2) Materialized commit opens validly in OpenUSD and omits .git and unrelated_staged.usda.
    let verified_tree = tempfile::tempdir().expect("create verification materialization directory");
    repository
        .materialize_revision(&new_revision, verified_tree.path())
        .expect("materialize committed revision");
    assert!(
        !verified_tree.path().join(".git").exists(),
        "write_source_tree must exclude .git entries from committed trees"
    );
    assert!(
        !verified_tree
            .path()
            .join("scenes/unrelated_staged.usda")
            .exists(),
        "unrelated pre-staged file must not enter the committed tree"
    );
    let stage = Stage::open(
        verified_tree
            .path()
            .join("scenes/scene_a.usda")
            .to_str()
            .expect("UTF-8 materialized scene_a path"),
    )
    .expect("open materialized scene_a stage");
    assert!(
        stage
            .prim(sdf::path("/SceneA_V2").unwrap())
            .expect("resolve /SceneA_V2 prim")
            .is_valid()
            .expect("query /SceneA_V2 validity"),
        "materialized commit must contain updated SceneA_V2 prim"
    );

    // 3) Unrelated working-tree file remains on disk untouched.
    assert!(
        root.join("scenes/unrelated_staged.usda").is_file(),
        "create_commit must not delete unrelated working-tree files"
    );

    // 4) Characterize the documented whole-index rewrite gap:
    //    Repository::create_commit writes index_from_tree(&tree_id), wiping pre-staged index entries.
    let staged_after =
        String::from_utf8(run_git(root, &["diff", "--cached", "--name-only"]).stdout)
            .expect("UTF-8 git diff --cached output after commit");
    assert!(
        staged_after.trim().is_empty(),
        "current Repository::create_commit overwrites .git/index via index_from_tree, clearing pre-staged entries (got: {staged_after:?})"
    );
    assert!(
        repository
            .working_tree_status()
            .expect("read working tree status after commit")
            .dirty,
        "unrelated_staged.usda remains dirty as an untracked worktree file after index reset"
    );
}

#[test]
fn project_commit_service_characterizes_unborn_head_seeding_and_post_baseline_scene_scope() {
    // Part A: Unborn-HEAD full-tree seeding gap.
    let unborn_workspace = tempfile::tempdir().expect("create unborn-HEAD workspace");
    let unborn_projects = unborn_workspace.path().join("projects");
    fs::create_dir(&unborn_projects).expect("create projects parent directory");
    let mut unborn_service =
        ProjectApplicationService::open(unborn_workspace.path().join("workspace.json"))
            .expect("open ProjectApplicationService");
    let unborn_project = unborn_service
        .create_project(&unborn_projects, "UnbornAudit")
        .expect("create temporary Project");
    let unborn_root = unborn_projects.join("UnbornAudit");
    configure_git_identity(&unborn_root);

    let arch_unborn = unborn_service
        .create_scene(
            unborn_project.id,
            ProjectWriteTarget::Project(unborn_project.id),
            "Architecture",
        )
        .expect("create Architecture scene");
    let _mep_unborn = unborn_service
        .create_scene(
            unborn_project.id,
            ProjectWriteTarget::Project(unborn_project.id),
            "MEP",
        )
        .expect("create MEP scene");

    // Commit ONLY Architecture while HEAD is still unborn.
    let first_commit = unborn_service
        .commit(ProjectCommitRequest {
            project_id: unborn_project.id,
            target: ProjectCommitTarget::Scene(arch_unborn.scene_id),
            message: "First scoped scene commit on unborn HEAD".to_owned(),
        })
        .expect("commit Architecture on unborn HEAD");
    let unborn_repo = Repository::open(&unborn_root).expect("open unborn audit repository");
    let unborn_materialized = tempfile::tempdir().expect("create unborn verification directory");
    unborn_repo
        .materialize_revision(
            &RevisionId::new(first_commit.revision.id),
            unborn_materialized.path(),
        )
        .expect("materialize first commit");
    assert!(
        unborn_materialized.path().join("scenes/MEP.usda").is_file(),
        "current commit service seeds the entire working tree on unborn HEAD, pulling unselected scenes/MEP.usda into the initial Scene commit"
    );

    // Part B: Post-baseline Scene scope isolates unrelated sibling Scenes while pulling ancestors.
    let scoped_workspace = tempfile::tempdir().expect("create post-baseline workspace");
    let scoped_projects = scoped_workspace.path().join("projects");
    fs::create_dir(&scoped_projects).expect("create projects parent directory");
    let mut service =
        ProjectApplicationService::open(scoped_workspace.path().join("workspace.json"))
            .expect("open ProjectApplicationService");
    let project = service
        .create_project(&scoped_projects, "ScopedAudit")
        .expect("create temporary Project");
    let project_root = scoped_projects.join("ScopedAudit");
    configure_git_identity(&project_root);

    let arch = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Architecture",
        )
        .expect("create Architecture scene");
    let floor1 = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Scene(arch.scene_id),
            "Floor1",
        )
        .expect("create nested Floor1 scene under Architecture");
    let mep = service
        .create_scene(project.id, ProjectWriteTarget::Project(project.id), "MEP")
        .expect("create sibling MEP scene");

    let baseline = service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Baseline project commit".to_owned(),
        })
        .expect("create baseline project commit");
    let baseline_id = RevisionId::new(baseline.revision.id);

    // Modify the target child Scene (Floor1), its ancestor (Architecture), and an unrelated sibling (MEP).
    add_scene_prim_marker(&project_root, floor1.scene_id, "Floor1Edit");
    add_scene_prim_marker(&project_root, arch.scene_id, "AncestorArchEdit");
    add_scene_prim_marker(&project_root, mep.scene_id, "UnrelatedMepEdit");

    let scoped_commit = service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Scene(floor1.scene_id),
            message: "Commit Floor1 scene".to_owned(),
        })
        .expect("commit Floor1 scene");
    let scoped_id = RevisionId::new(scoped_commit.revision.id);

    let repo = Repository::open(&project_root).expect("open scoped audit repository");
    let changed_paths: BTreeSet<PathBuf> = repo
        .changed_paths_between(&baseline_id, &scoped_id)
        .expect("compute changed paths for Floor1 commit")
        .into_iter()
        .collect();

    assert!(
        changed_paths.contains(&PathBuf::from("scenes/Floor1.usda")),
        "selected Floor1 scene must be committed; got {changed_paths:?}"
    );
    assert!(
        changed_paths.contains(&PathBuf::from("scenes/Architecture.usda")),
        "current scene_commit_closure walks ancestors and pulls ancestor Architecture edits into Floor1 commit; got {changed_paths:?}"
    );
    assert!(
        !changed_paths.contains(&PathBuf::from("scenes/MEP.usda")),
        "unrelated sibling MEP scene must remain excluded from Floor1 commit; got {changed_paths:?}"
    );
    assert!(
        repo.working_tree_status()
            .expect("query repository dirty status after scoped commit")
            .dirty,
        "unrelated sibling MEP edit must remain dirty in the working tree after scoped commit"
    );
}
