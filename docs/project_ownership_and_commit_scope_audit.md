# Project Ownership & Git Commit Scope Audit

## 1. Purpose and Scope

This document establishes an auditable engineering baseline of Project Tree file ownership, shared-file dependency closures, canonical versus derived storage boundaries, current Git commit execution, and frontend Project Tree commit surfaces across `bevy_openusd` and `UsdHubUI`.

All findings below are grounded in exact inspected source files and symbols from the current workspace:

- **Backend (`bevy_openusd`):**
  - `crates/usd_project/src/manifest.rs` (`PROJECT_MANIFEST_SCHEMA_VERSION`, `ProjectManifestV1`, `ValidatedProjectManifest`, `SceneManifestEntry`, `ModelManifestEntry`, `StorageKey`)
  - `src/project/storage/{layout,ignore}.rs` (`ProjectStorageLayout`, `authored_relative_project_asset_path`, `install_managed_ignore`)
  - `src/project/scene/{authoring,publication,root}.rs`, `src/project/scene/members/{authoring,placement,linked_sync}.rs`, `src/project/scene/timeline/propagation.rs`
  - `src/project/assets/closure/scene_service.rs` (`scene_dependency_closure`, `scene_commit_closure`)
  - `src/project/models/{import,preparation,service,link}.rs`, `src/project/models/wrapper/mod.rs`, `src/project/models/cad/artifact.rs`
  - `src/history/commit/{service,worktree,runtime,pipeline}.rs`, `src/history/branch_service.rs`, `src/document/runtime/authority/mod.rs`
  - `crates/usd_git/src/{repository,branch,commit}.rs` (`GitRepository`, `Repository`, `CommitRequest`, `WorkingTreeStatus`)
  - `crates/project_protocol/src/write.rs` (`ProjectCommitTarget`, `ProjectCommitRequest`, `ProjectCommitResponse`)
- **Frontend (`UsdHubUI`, inspected read-only):**
  - `apps/desktop/src/features/projects/{actions,controller_actions,controller_dialog_dispatch,controller_lifecycle,controller_scene_write,dialogs,tree,gateway_write}.rs`
  - `apps/desktop/src/components/projects/{dialogs,dialog_content}.rs`

### Core Authority Invariants

1. **Canonical persistence authority:** Git-tracked `project.json` and canonical ASCII `.usda` layers (`<root_storage_key>.usda`, `scenes/<storage_key>.usda`, `models/<storage_key>/model.usda`, and localized closures under `imports/`) are the sole persistent authoring authority.
2. **Whole-file Git boundary:** Git tracks whole files as tree/blob objects. USD composition layers and `project.json` are file-level artifacts; per-object or per-instance staging within a shared file is not possible without altering unrelated opinions in that file.
3. **Derived and local state separation:** Everything under `.usdhub/cache/`, `.usdhub/recovery/`, `.usdhub/links/`, and `.usdhub/.transactions/` is local, derived, or transient state and is excluded from Git commits.

---

## 2. Project Tree Node Ownership Table

### Manifest Schema & Storage Key Rules

In `crates/usd_project/src/manifest.rs`:

- `PROJECT_MANIFEST_SCHEMA_VERSION = 2` (`manifest.rs:10`).
- `StorageKey::new` (`manifest.rs:42-57`) enforces a single safe path component: non-empty, not `.` or `..`, no `/`, `\`, or `\0`, and no Windows drive-relative prefix (`X:`).
- `ProjectManifestV1::validate` (`manifest.rs:157-210`) enforces:
  - exact schema version match (`2`),
  - non-empty project and display names,
  - unique `SceneId` across `scenes`, unique `ModelId` across `models`,
  - **globally unique `StorageKey` across both `scenes` and `models` combined** (`manifest.rs:165-193`),
  - valid `ModelSourceKind`,
  - registered `ProjectRoot::Scene(id)` or `ProjectRoot::Model(id)`.
- `ProjectManifestV1::canonicalized` (`manifest.rs:150-155`) sorts `scenes` and `models` deterministically by UUID before JSON serialization.
- Once canonical `project.json` exists at the repository root (`ProjectStorageLayout::canonical_manifest_present`, `src/project/storage/layout.rs:58-60`), all readable path resolvers refuse to fall back to pre-v2 `.usdhub/` legacy paths (`layout.rs:66-193`, `src/project/scene/publication.rs:68-86`, `src/project/models/wrapper/mod.rs:42-59`).

### Node-by-Node Ownership Matrix

| Project Tree Node Kind | Identity & Protocol Anchor | Authoritative Git-Tracked Owned Files | Shared / Cross-Node Files Mutated | Excluded Local / Derived Files (Never Committed) |
| --- | --- | --- | --- | --- |
| **Project** | `ProjectId`, `ProjectManifestV1` (`manifest.rs:91-99`) | `project.json` (`layout.rs:45-47`), `.gitignore` managed block (`ignore.rs:10-15, 37-55`), plus all registered Root/Child Scenes, Models, and `imports/` closures | Owns the whole repository worktree; commits with `ProjectCommitTarget::Project` synchronize the entire tree minus excluded prefixes (`commit/service.rs:90-93`) | `.git/`, `.usdhub/cache/` (including `.usdhub/cache/objects/` and `.usdhub/cache/semantic-snapshots.db`), `.usdhub/recovery/`, `.usdhub/links/`, `.usdhub/.transactions/` (`commit/service.rs:432-438`, `commit/runtime.rs:28`) |
| **Root Scene (Protected Project Root)** | `ProjectRoot::Scene(SceneId)` with `usdhub:protectedRoot = true` (`scene/root.rs:24-83`, `scene/authoring.rs:38, 133-148`) | `<root_storage_key>.usda` at repository root (`layout.rs:82-84`, `scene/publication.rs:88-98`); `imports/scenes/<scene_id>/...` if adopted/linked (`layout.rs:151-164`) | Entry in `project.json`; modified whenever top-level Scene/Model placements or transitive child timeline ranges propagate upward (`timeline/propagation.rs:161-190`) | `.usdhub/cache/scenes/<scene_id>/...`, `.usdhub/recovery/`, `.usdhub/.transactions/` |
| **Child Scene (Standard / Adopted)** | `SceneManifestEntry { id: SceneId, storage_key, display_name }` (`manifest.rs:276-282`) | `scenes/<storage_key>.usda` (`layout.rs:86-89`); `imports/scenes/<scene_id>/...` for adopted source closures (`layout.rs:151-164`) | Entry in `project.json`; parent Scene `.usda` holding its `SceneMemberTarget::Scene` placement; every transitive ancestor Scene `.usda` updated by `prepare_ancestor_timelines` (`timeline/propagation.rs:33-190`) | `.usdhub/cache/scenes/<scene_id>/...`, `.usdhub/.transactions/` |
| **Linked Scene** | `SceneManifestEntry` + canonical `/SceneRoot/Source` linked marker (`models/link.rs:22, 160-170`) | `scenes/<storage_key>.usda` (or `<root_storage_key>.usda` if root); synchronized localized closure under `imports/scenes/<scene_id>/...` (`members/linked_sync.rs:129-140, 174-230`) | Same shared files as Child Scene (`project.json`, parent placement layer, transitive ancestor timeline layers updated during `sync_linked_scene_atomic`, `linked_sync.rs:197-227`) | Machine-local binding `.usdhub/links/<scene_id>.json` (`models/link.rs:24-43`, schema v2 containing absolute external `source_path` and `source_fingerprint`); transient staging under `.usdhub/.transactions/sync-<uuid>/` (`linked_sync.rs:142-158`) |
| **Model** | `ModelManifestEntry { id: ModelId, source_kind, storage_key, display_name }` (`manifest.rs:284-290`) | `models/<storage_key>/model.usda` wrapper (`layout.rs:135-139`, `wrapper/mod.rs:42-59`); localized source closure `imports/models/<model_id>/...` (`layout.rs:166-179`); for CAD imports, `imports/models/<model_id>/.nemeton-cad-import.json` (`wrapper/mod.rs:351-360`, `cad/artifact.rs:26-38`) | Entry in `project.json`; every parent Scene `.usda` placing it via `SceneMemberTarget::Model(model_id)` and transitive ancestor timeline layers (`wrapper/mod.rs:394-456`); **shared across all referencing Scenes** | `.usdhub/cache/models/...`, temporary CAD conversion workspace (`tempfile` prefix `nemeton-cad-`, `cad/artifact.rs:134-137`), `.usdhub/.transactions/<uuid>/` (`wrapper/mod.rs:297-302`) |
| **SceneMember Placement** | `SceneMember { id: SceneMemberId, target: SceneMemberTarget, name, transform }` (`crates/usd_project/src/scene.rs:36-49`) | **No standalone file.** Authored inline inside its owning parent Scene's `.usda` layer as an `Xform` prim (`/SceneRoot/Members/...`) carrying `customData`, prepended `sdf::Reference` with relative asset path, `ui:displayName`, `xformOp:transform` (`matrix4d`), and `xformOpOrder` (`members/authoring.rs:23-70`, `members/placement.rs:5-38`) | Owns no independent file; shares its parent Scene `.usda` file with sibling placements and references the target Scene or Model file (`SceneMemberTarget::Scene` or `SceneMemberTarget::Model`) | None directly (invalidates parent and ancestor Scene caches on mutation) |

### Asymmetry Between `.gitignore` and Commit Exclusions

- `src/project/storage/ignore.rs:10-15` writes only `.usdhub/cache/` and `.usdhub/recovery/` into the managed `.gitignore` block (`install_managed_ignore`).
- `src/history/commit/service.rs:432-438` (`is_excluded`) excludes five prefixes from commit tree synchronization: `.git`, `.usdhub/cache`, `.usdhub/recovery`, `.usdhub/links`, and `.usdhub/.transactions`.
- Consequence: `.usdhub/links/<scene_id>.json` and leftover `.usdhub/.transactions/` files are excluded from commits by `is_excluded`, yet are **not** listed in the managed `.gitignore` block, so `working_tree_status()` (which checks `UntrackedFiles::Files` in `crates/usd_git/src/branch.rs:51-62`) can report the repository as dirty even when only local link/transaction files exist.

---

## 3. Shared-File and Dependency Closure Graph

### How Shared Models and Composed Scenes Couple Files

1. **Multi-scene Model sharing:** A single `Model` definition (`models/<storage_key>/model.usda` referencing `../../imports/models/<model_id>/...`) can be referenced by any number of `Scene` layers via `SceneMemberTarget::Model(model_id)` (`src/project/scene/members/authoring.rs:37-50`). Each referencing Scene stores its own relative `sdf::Reference` and placement `xformOp:transform` inside its own `.usda` file, so placement edits in Scene A (`scenes/scene_a.usda`) and Scene B (`scenes/scene_b.usda`) are file-separable, while any edit to `models/<storage_key>/model.usda` or `imports/models/<model_id>/...` affects **both** Scenes.
2. **Multi-parent Scene composition and timeline propagation:** Child Scenes can be referenced via `SceneMemberTarget::Scene(child_id)`. When a child Scene or placed Model changes playback time metadata, `prepare_ancestor_timelines` (`src/project/scene/timeline/propagation.rs:161-190`) walks all transitive ancestors in child-first topological order (`affected_ancestors_child_first`, lines 33-102) and rewrites each ancestor `.usda` file.
3. **Shared Project manifest:** `project.json` is a single file shared by the Project and every Scene and Model entry. Adding, renaming, or deleting any node mutates `project.json`.

### Current Closure Algorithms (`src/project/assets/closure/scene_service.rs`)

- **`scene_dependency_closure` (`scene_service.rs:11-34`):** Downward-only BFS/DFS starting at `root_scene`. Collects `root_scene`, all transitive descendant Scenes (`SceneMemberTarget::Scene`), and all Models (`SceneMemberTarget::Model`) referenced by those Scenes. Used for Scene export.
- **`scene_commit_closure` (`scene_service.rs:39-84`):**
  1. Walks **downward** from `root_scene` to collect all descendant Scenes (`lines 46-56`).
  2. Builds a reverse adjacency map `parents: HashMap<SceneId, Vec<SceneId>>` across every Scene in `project.json` (`lines 57-64`).
  3. Walks **upward** from every Scene in `scenes` through `parents` to a fixed point (`lines 65-72`), pulling in the Protected Root Scene and every transitive ancestor.
  4. Collects all Models referenced by **every** Scene in the expanded set (including Models referenced only by ancestors or siblings attached to pulled-in ancestors if reached via upward edges) (`lines 74-81`).

Note: `scene_commit_closure` currently performs this bidirectional expansion **silently** without surfacing which additional ancestor Scenes or shared Models were pulled into the commit scope.

### Why Per-Object / Per-Instance Staging Is Impossible

- `usd_git::Repository::create_commit` (`crates/usd_git/src/repository.rs:259-326`) builds a Git tree by reading whole regular files from a staging directory (`write_source_tree`).
- A single `.usda` layer (for example `scenes/scene_a.usda`, `models/shared_pump/model.usda`, or `imports/models/<id>/model.usda`) may contain multiple placements, prims, or shared geometry definitions. Git cannot stage one prim or one placement inside a file without staging the entire file blob (or synthesizing a separate layer file, which would diverge from the working tree).
- Likewise, two `SceneMember` placements of the same Model in two Scenes share `models/<key>/model.usda` and `imports/models/<id>/...`; a commit targeting only one Scene cannot partially commit edits inside the shared Model file for one consumer without affecting the other.

### Scoped Commit Classification Rules

| Scenario | File-Level Separability | Required Scoped-Commit Disposition |
| --- | --- | --- |
| Edits confined to selected Scene's own `scenes/<key>.usda` (and its private `imports/scenes/<id>/...`), with no dirty shared Model, ancestor, or manifest | **Separable** | Committable directly for the selected Scene without scope expansion. |
| Selected Scene references a dirty shared Model (`models/<key>/model.usda` or `imports/models/<id>/...`) also referenced by unselected Scenes | **Shared across nodes** | **Requires explicit user scope approval** showing all affected Scenes/Models before staging the shared Model files. |
| Selected Scene has dirty descendant Scenes or dirty ancestor Scenes (composition/timeline propagation) | **Coupled across hierarchy** | **Requires explicit user scope approval** listing every expanded ancestor/descendant file. |
| Unborn `HEAD` (first commit in repository) when user selects a single Scene or Model | **Requires repository bootstrap** | **Requires explicit user scope approval** for initial `project.json`, `.gitignore`, and protected Root Scene — must not silently commit unselected sibling Scenes/Models. |
| Single file contains mixed edits spanning selected and unselected nodes (e.g., two placements or unrelated prim edits in one `.usda`, or unmergeable `project.json` changes) | **Non-separable / ambiguous** | **Reject as scope conflict**; never silently perform partial per-instance staging or drop unselected edits. |
| Orphan/unregistered file, invalid manifest, symlink escaping root, or worktree/index divergence after preview | **Ambiguous / stale** | **Fail closed** and require re-preview against current `HEAD`, index, file hashes, and live revisions. |

---

## 4. Current `GitRepository` and Commit Service Execution Flow

### `history::commit::service::commit` (`src/history/commit/service.rs:21-266`)

1. **Validation (`service.rs:25-35`):** Resolves `project_id` through `service.validated_project(project_id)`, verifies `request.target` via `validate_target` (`Project` or registered `Scene(scene_id)`), and rejects blank messages (`CommitMessageInvalid`).
2. **Serialization & Live Lease (`service.rs:37-49`):** Acquires the per-Project mutex (`publication_coordinator.publisher(project_id)`), invokes `runtime_authority.begin_commit(...)` to obtain `Option<ProjectRuntimeSnapshot>`, and wraps the lease in `RuntimeLeaseGuard` (`src/history/commit/runtime.rs:85-137`), which spawns a 5-second `LeaseHeartbeat` thread (`runtime.rs:29-80`) and aborts the lease on drop if not cleared.
3. **Repository Open & Dirty Check (`service.rs:50-60`):** Opens `usd_git::Repository::open(&project_root)`. Fails with `NothingToCommit` only when `!working_tree_status().dirty && runtime_snapshot.is_none()`.
4. **HEAD Materialization (`service.rs:62-69`):** Reads `previous_revision = repository.head()`. Creates a temporary staging directory (`tempfile::tempdir()`). If `HEAD` exists, calls `repository.materialize_revision(head.id(), staging.path())` (`crates/usd_git/src/repository.rs:239-257`).
5. **Live Publication Pre-Check (`service.rs:70-82`):** If a `runtime_snapshot` is active, calls `LiveWorktreePublication::prepare` (`src/history/commit/worktree.rs:25-65`), verifying the single active Scene's canonical file path and requiring that either disk bytes match `snapshot.root_layer`, disk bytes match `HEAD` (modulo CRLF/LF via `same_source_bytes`), or — for an uncommitted Scene — `blake3(disk_bytes) == snapshot.opened_root_digest`. Any other disk change fails with `ConcurrentChange`.
6. **Unborn-HEAD Seeding (`service.rs:84-89`):** If `previous_revision.is_none()`, calls `synchronize_tree(&project_root, staging.path(), Path::new(""))`, copying the **entire** non-excluded working tree into staging regardless of whether `request.target` is `Project` or `Scene(scene_id)`.
7. **Target Synchronization (`service.rs:90-97`):**
   - `ProjectCommitTarget::Project`: runs `synchronize_tree` across the full project root (skipping `is_excluded` paths, removing deleted entries from staging, rejecting symlinks/non-regular files).
   - `ProjectCommitTarget::Scene(scene_id)`: runs `synchronize_scene_scope` (`service.rs:292-322`):
     1. Computes `(scenes, models) = scene_commit_closure(project_root, manifest.raw(), scene_id)`.
     2. Calls `synchronize_manifest_scope` (`service.rs:335-373`), which reads staged `project.json` (from `HEAD`), upserts **only** the `scenes` and `models` entries inside the closure from the current manifest, validates, canonicalizes, and rewrites staged `project.json` (note: removals of deleted scenes/models are not pruned in `synchronize_manifest_scope`, and `manifest.name`/`manifest.root` changes are not merged).
     3. Copies each closure Scene `.usda`, readable scene import directory, model wrapper directory, and readable model import directory from worktree into staging.
8. **Runtime Overlay & Original Verification (`service.rs:98-115`):** If `runtime_snapshot` is present, validates the lease (`runtime_authority.validate_commit`), calls `overlay_runtime_snapshot` (`src/history/commit/runtime.rs:139-185`) to write `snapshot.root_layer` into staging and reopen/traverse it with `openusd::usd::Stage::open`, then calls `live_publication.verify_original()`.
9. **Git Commit Creation (`service.rs:116-118`, `crates/usd_git/src/repository.rs:259-289`):** Calls `repository.create_commit(CommitRequest::new(request.message.trim(), staging.path()))`:
   - `write_source_tree` (`repository.rs:291-326`) recursively writes blobs and tree objects from `staging.path()`, skipping `.git` and rejecting non-regular files.
   - `self.inner.commit("HEAD", message, tree_id, parents)` updates `HEAD` to the new commit.
   - **`let mut index = self.inner.index_from_tree(&tree_id)?; index.write(...)?;`** replaces the entire `.git/index` with `tree_id`.
10. **Post-Commit Classification, Semantic Persistence & Live Flush (`service.rs:119-192`):**
    - Computes `changed_paths_between(previous, revision)` (`crates/usd_git/src/branch.rs:64-91`). On error, conservatively invalidates all Project cache targets fail-closed.
    - If `runtime_snapshot` was active:
      - Best-effort `persist_semantic_snapshot` (`commit/runtime.rs:189-225`) extracts `SemanticConfig::default()` from the staged Scene and writes to `.usdhub/cache/semantic-snapshots.db` (Turso).
      - Re-verifies `HEAD == revision` and `validate_commit`, atomically writes `snapshot.root_layer` to the live Scene file on disk via `LiveWorktreePublication::publish` (`commit/worktree.rs:78-106`), calls `finish_commit`, and clears `runtime_lease`.
11. **Summary Refresh & Cache Invalidation (`service.rs:193-265`):** Reloads canonical manifest, recomputes Project Tree counts and repository summary, and enqueues affected `ProjectCacheTarget` invalidations (`enqueue_targets_for_mutation` or `enqueue_targets_for_mutation_if_uncovered`).

### Related Git Services

- **`history::commit::pipeline::commit_live_stage` (`src/history/commit/pipeline.rs:17-146`):** Lower-level single-stage commit pipeline that requires an existing `HEAD`, materializes `HEAD`, exports one `LiveStage` root layer via `usd_bevy::authoring::save_stage_as`, calls `Repository::create_commit` (same whole-index overwrite), and persists a semantic snapshot.
- **`history::branch_service::switch_branch` (`src/history/branch_service.rs:16-322` + `crates/usd_git/src/branch.rs:120-234`):** Requires a clean working tree (`DirtyWorkingTree` error otherwise), checks out an existing local branch (`refs/heads/<name>`), updates `HEAD` symbolically, and reconciles Scene caches. Branch creation, deletion, and merging are not yet implemented in `usd_git` or `branch_service`.

---

## 5. Concrete Gap Register for Scoped Commits and Source Snapshots

| # | Gap | Verified Code Anchor | Current Behavior & Risk | Required Target Capability |
| --- | --- | --- | --- | --- |
| **1** | **Whole-index rewrite on commit** | `crates/usd_git/src/repository.rs:284-288` (`Repository::create_commit`) | After creating a commit from `source_directory`, `create_commit` executes `self.inner.index_from_tree(&tree_id)` and overwrites `.git/index` wholesale. Any unrelated pre-staged index entries are silently discarded (dropping them back to unstaged/untracked worktree state). | Selective tree/index update that advances only the approved committed paths in `.git/index` while preserving unrelated staged index entries and untouched worktree files. |
| **2** | **Unborn-HEAD full-tree seeding** | `src/history/commit/service.rs:84-89` (`commit`) | When `previous_revision.is_none()`, `commit()` unconditionally runs `synchronize_tree(&project_root, staging.path(), Path::new(""))` even for `ProjectCommitTarget::Scene(scene_id)`, silently committing unrelated Scenes and Models in the first commit without scope preview or approval. | Explicit unborn-HEAD bootstrap scope calculation that includes only required repository bootstrap files (`project.json` scoped to approved nodes, `.gitignore`, protected Root Scene) plus explicitly approved targets, or requires explicit user approval before committing additional nodes. |
| **3** | **Target granularity & approval-token gap** | `crates/project_protocol/src/write.rs:241-251` (`ProjectCommitTarget`, `ProjectCommitRequest`), `src/history/commit/service.rs:90-97` | `ProjectCommitTarget` only supports `Project` or a single `Scene(SceneId)`. There is no `Model(ModelId)` target, no multi-node selection set, no dry-run commit-scope preview DTO, and no approval token binding the preview to `HEAD`, index state, file digests, and live revisions. | Multi-node / Scene / Model / Project commit target model, read-only scope-preview endpoint returning owned/expanded/shared/conflicting files, and tamper-evident approval token verified atomically at commit time (fail closed on drift). |
| **4** | **Silent shared-file & ancestor expansion** | `src/project/assets/closure/scene_service.rs:39-84` (`scene_commit_closure`), `src/history/commit/service.rs:292-322` (`synchronize_scene_scope`), `service.rs:335-373` (`synchronize_manifest_scope`) | `scene_commit_closure` silently pulls in all descendants, all transitive ancestors (`parents`), and every shared Model in that connected component. No shared-file conflict detection exists, no approval prompt is raised for expanded files, and `synchronize_manifest_scope` only upserts entries without handling scoped deletions or root/name changes cleanly. | Explicit dependency-closure classification distinguishing exclusive owned files, expandable shared/ancestor files requiring approval, and non-separable shared-file conflicts that must reject commit rather than partially staging. |
| **5** | **Single-scene live-lease & auto-save gap** | `src/document/runtime/authority/mod.rs:22-30` (`ProjectRuntimeSnapshot`), `src/history/commit/runtime.rs:139-185` (`overlay_runtime_snapshot`), `src/history/commit/worktree.rs:25-106` (`LiveWorktreePublication`) | Runtime lease snapshots cover at most **one** active `LiveStage` Scene root layer (`snapshot.scene_id`, `snapshot.root_layer`). `LiveWorktreePublication::prepare` rejects any disk-modified file where `original != snapshot` and `original != head` with `ConcurrentChange`, instead of supporting scoped multi-layer auto-save while keeping unselected live edits intact in memory and on disk. | Scoped multi-layer live save/commit coordination that saves and commits only approved live layers, rejects overlapping live/disk conflicts clearly, and preserves unselected live edits and dirty worktree files untouched. |
| **6** | **Importer provenance & source-snapshot baseline gap** | `src/project/models/cad/artifact.rs:26-38, 252-264` (`CadProvenance`), `src/project/models/wrapper/mod.rs:351-360`, `crates/usd_project/src/manifest.rs:91-99, 284-290` (`ProjectManifestV1`, `ModelManifestEntry`) | CAD imports persist `imports/models/<model_id>/.nemeton-cad-import.json` with `baseline_recoverability: "unavailable"`, native USD imports record no provenance manifest, and `ModelManifestEntry` (schema v2) has no source-snapshot baseline reference, profile hash/version provenance, or hidden Git ref retention (`refs/...`) for baseline recovery and reimport diffing. | Per-model immutable source-snapshot baseline retention (hidden Git refs or explicit missing-baseline status), manifest/provenance recording of applied converter/profile recipe hashes, and reimport comparison against retained source snapshots without polluting normal user branch history. |
| **7** | **Frontend Project Tree commit & Git workflow surface gap** | `UsdHubUI/apps/desktop/src/features/projects/actions.rs:8-25, 79-128`, `controller_dialog_dispatch.rs:146-176`, `controller_lifecycle.rs:132-212`, `gateway_write.rs:316-331, 452-458`, `components/projects/dialog_content.rs:157-196` | `ProjectUiAction` exposes only `CommitProject` and `CommitScene` (no `CommitModel`, no multi-node selection); `ProjectDialog::Commit` is a message-only input form with no file/scope preview or shared-file approval step; `ProjectWriteGateway` only wraps `commit_project`, `commit_scene`, and `switch_branch` (no branch create/delete/merge UI or preview/approve IPC). | Project Tree multi-target commit actions (including Model nodes), interactive commit-scope preview with explicit shared-file/dependency expansion confirmation, conflict diagnostics, and branch lifecycle controls backed by typed backend protocol contracts. |

---

## 6. Automated Characterization Evidence

Deterministic integration characterization tests covering this audit are registered in `bevy_openusd/Cargo.toml` as `project_ownership_audit` (`tests/integration/versioning/project_ownership_audit.rs`):

1. **Manifest schema & storage-key validation:** Verifies `PROJECT_MANIFEST_SCHEMA_VERSION == 2`, `StorageKey` path-safety rules, cross-table duplicate `StorageKey` rejection across Scenes and Models, missing root target rejection, and deterministic `canonicalized()` ordering.
2. **Multi-scene shared-model ownership graph & conflict detection:** Constructs an on-disk canonical Project layout with two Scenes referencing one shared Model and one exclusive Model, validates composition through `openusd::usd::Stage::open`, proves independent Scene layers are file-separable while the shared Model wrapper and import closure belong to both Scenes, excludes `.usdhub/{cache,recovery,links,.transactions}`, and flags shared-file expansion and non-separable partial-file conflict instead of authorizing per-instance staging.
3. **`GitRepository` whole-index rewrite characterization & `.git` exclusion:** Reproduces `Repository::create_commit` on a temporary Git repository containing a pre-staged unrelated file, proving that (a) only the staged directory's delta enters the commit tree (`changed_paths_between` and `materialize_revision`), (b) `.git` entries inside the staging tree are excluded, (c) the unrelated file remains intact in the working tree, and (d) `.git/index` is overwritten wholesale via `index_from_tree`, clearing unrelated pre-staged index entries.
4. **Commit service unborn-HEAD seeding & post-baseline Scene scope characterization:** Exercises `ProjectApplicationService::commit` end-to-end against temporary Projects to verify (a) unborn-HEAD full-tree seeding includes unselected sibling Scenes on the initial Scene commit, (b) post-baseline Scene commits isolate unrelated sibling Scenes while keeping their working-tree edits dirty, and (c) nested Scene commits pull in ancestor Scene edits via `scene_commit_closure`.
