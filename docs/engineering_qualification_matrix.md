# Nemeton — Engineering Qualification & Verification Matrix

This document records the consolidated functional verification matrix across workspace UI, viewport interaction, rendering and camera controls, CAD/USD importation and runtime source backing, semantic extraction and comparison, engineering profile migration, and Git synchronization workflows.

Status taxonomy used throughout this matrix:

- **`VERIFIED_AUTOMATED`**: Covered by deterministic automated unit, contract, integration, and/or Playwright E2E and accessibility (`@a11y`) tests.
- **`VERIFIED_PARTIAL_HARDWARE_RUNTIME`**: Automated logic, state-machine, protocol, and headless harness tests pass; interactive native GPU, Windows WebView2, Solari ray-traced rendering, OS file picker, or linked Revit export runtime checks remain environment-bound and are documented explicitly.
- **`DISPOSITION_SAFE_FALLBACK`**: Evaluated empirically and closed with the safe canonical fallback active (an inactive optimization is never reported as enabled).
- **`DEFERRED`**: Explicitly deferred pending real-scene GPU profiling baselines.
- **`NOT_EXECUTED`**: Optional experimental scope formally skipped.

---

## 1. Runtime Source Backing & Rendering Optimization Policies

| Capability Area | Verified Backend Commit (`bevy_openusd`) | Verified Frontend Commit (`UsdHubUI`) | Runtime Policy & Evidence |
| --- | --- | --- | --- |
| USDA vs. USDC format qualification & format-aware layer binding | `b68f6cfb7bab2b514e8ce53bc4f5bd8ba29db893`, `e261268cde3cbf40ba57d5d56f8508daec4850e6` | `06ad9faa62b5478a368013128e625eb309c10e1d` | `VERIFIED_AUTOMATED` — Strict order-preserving authored equivalence, canonical logical layer identity, explicit `.usda` saves via `tf::SafeOutputFile`. |
| Per-layer binary mirrors, CAS leases, dirty-worktree & historical admission | `09fdb490ea3d38ca32edd204f162e6a9311cba6c`, `d3c8a92093e283e9fb9d142f6cd65b115348f591` | `06ad9faa62b5478a368013128e625eb309c10e1d` | `VERIFIED_AUTOMATED` — Shared CAS mirror storage, continuous reader pin leases, conservative garbage collection, and clean canonical fallback. |
| Binary source-backing runtime activation policy | `8fa37aa8c1d26c4cfd7b0d75c0af62e9c82d3e36`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `06ad9faa62b5478a368013128e625eb309c10e1d` | **`DISPOSITION_SAFE_FALLBACK`** — End-to-end and heap benchmarks did not meet activation cost/benefit thresholds; runtime binary backing remains **`Disabled (CostPolicyExceeded)`** with canonical `.usda` active. |
| Live binary backing rebind without full recomposition | — | — | **`NOT_EXECUTED`** — Optional rebind skipped while binary source backing remains disabled. |
| Rendering instrumentation, render derivatives, Morton spatial chunks, feature edges & quality governor | `1502f678e3515e2092bee751cd6529c3dff21c7a`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `9b228bd09504ec4409fa3474fa8b7a45900b0551`, `fe9bdc5d7678710402a114f2e4cb8c3daab0b3b0` | `VERIFIED_AUTOMATED` / `VERIFIED_PARTIAL_HARDWARE_RUNTIME` — GPU timestamp decoding, opt-in `meshopt` derivatives, 63-bit isotropic Morton chunks, `30°` feature edges, `ViewQualityGovernor`, `DemandRenderScheduler`, and `LegacyOnly`-default native bulk read-model IPC (`viewport_protocol::native::bulk`). |
| Ordinary/native repeated mesh instancing (beyond `PointInstancer`) & per-object GPU state storage buffer | `1502f678e3515e2092bee751cd6529c3dff21c7a` | — | **`DEFERRED`** — Pending real-scene GPU timestamp profiling baselines. |
| Experimental GPU allocator / meshlet / metis pipeline | — | — | **`NOT_EXECUTED`** — Optional GPU experiments skipped. |

---

## 2. Functional Acceptance Verification Matrix (44 Criteria)

### 2.1 UI and Workspace (Criteria 1–5)

| # | Functional Acceptance Criterion | Verified Commit(s) | Primary Automated Test Suites | Status & Honest Caveats |
| --- | --- | --- | --- | --- |
| 1 | Text selection follows the opt-in policy. | `UsdHubUI`: `f2f48ce0ef58b328cf0dd834b141ad3146cbb39d` | `UsdHubUI`: opt-in selection & Fluent token contract checks | `VERIFIED_AUTOMATED` |
| 2 | Shared Fluent menus work throughout the application. | `UsdHubUI`: `f2f48ce0ef58b328cf0dd834b141ad3146cbb39d`, `454f2b608114e984e2dea7225523680882283543` | `UsdHubUI`: menu & `@a11y` Playwright specs, `check_fluent_token_contract.py` | `VERIFIED_AUTOMATED` |
| 3 | Panel sizes persist independently of position. | `UsdHubUI`: `49767129a698d6b20fb57610360de4ae381e9375` | `UsdHubUI`: `panel_widths_tests`, `display_settings_tests`, `tests/ui/panel_preferences.spec.js` | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (mocked browser storage in Playwright; native host ordinary-close flush verified in unit tests, live desktop close smoke requires desktop session) |
| 4 | Panel dragging requires the full 1.5-second hold. | `UsdHubUI`: `49767129a698d6b20fb57610360de4ae381e9375` | `UsdHubUI`: `drag_state_tests`, `drag_pointer_tests`, `tests/ui/panel_preferences.spec.js` | `VERIFIED_AUTOMATED` |
| 5 | Project dialogs support typed paths and explicit Browse. | `bevy_openusd`: `947c215ac3c773a003ded79412fde8a0f3b612d7`; `UsdHubUI`: `57527f8b54c41b196f0837840e806df767fcb54c` | `bevy_openusd`: project location tests; `UsdHubUI`: project dialog Playwright specs & `src-tauri` `project_directory` tests | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (native OS modal file picker cancel/browse flows require desktop session) |

### 2.2 Viewport Interaction (Criteria 6–11)

| # | Functional Acceptance Criterion | Verified Commit(s) | Primary Automated Test Suites | Status & Honest Caveats |
| --- | --- | --- | --- | --- |
| 6 | Only one exclusive action owns viewport input. | `bevy_openusd`: `08421203962cc084d63937caea24d4ac0de869f4`; `UsdHubUI`: `c318f42fc416518a3957a5da463dbe044094eecb` | `bevy_openusd`: `viewport::navigation::input::*`, `interaction::*` | `VERIFIED_AUTOMATED` |
| 7 | Hierarchy-aware hover and Tab navigation work correctly. | `bevy_openusd`: `3da72d4227ce40904231e8eafa37af6d5c132029`; `UsdHubUI`: `12de9d2011ed9643aab7b1afe956cc5eca28046a` | `bevy_openusd`: `viewport::navigation::selection::*`; `UsdHubUI`: hierarchy group menu tests | `VERIFIED_AUTOMATED` |
| 8 | Directional rectangle selection respects geometry and clipping. | `bevy_openusd`: `3da72d4227ce40904231e8eafa37af6d5c132029`, `e037bfd45500c7ac71b046433d6fd1c3f1297a41`; `UsdHubUI`: `12de9d2011ed9643aab7b1afe956cc5eca28046a` | `bevy_openusd`: `rectangle_geometry_tests`, `rectangle_selection_tests`, `rectangle_visibility_tests` | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (exact geometry/clipping verified headlessly; live GPU visible-fragment readback requires GPU adapter) |
| 9 | Select-through remains independent of rendering occlusion. | `bevy_openusd`: `3da72d4227ce40904231e8eafa37af6d5c132029`, `8156a536c15ad776043271050af1d8f1f5bcedec` | `bevy_openusd`: `rectangle_visibility_tests`, `occlusion_tests` | `VERIFIED_AUTOMATED` |
| 10 | Toolbar and context menu execute the same registered actions. | `bevy_openusd`: `13b37cb87c1746dda813c44033c65811c6b3c490`, `2d9dd8fd9fe1e8d837b8db0f9bceee8b3a54880a`; `UsdHubUI`: `454f2b608114e984e2dea7225523680882283543`, `a17d0544bead7bd08202bc25eaa4754b4bbfe280` | `UsdHubUI`: context menu & toolbar unit/E2E specs; `bevy_openusd`: `interaction` action tests | `VERIFIED_AUTOMATED` |
| 11 | Surface alignment preserves projection and apparent scale. | `bevy_openusd`: `13b37cb87c1746dda813c44033c65811c6b3c490` | `bevy_openusd`: `surface_alignment_tests` | `VERIFIED_AUTOMATED` |

### 2.3 Rendering and Camera (Criteria 12–20)

| # | Functional Acceptance Criterion | Verified Commit(s) | Primary Automated Test Suites | Status & Honest Caveats |
| --- | --- | --- | --- | --- |
| 12 | Perspective and orthographic switching preserve camera framing. | `bevy_openusd`: `db1b85914d75faba96bfadf1cd104075f73aba02`; `UsdHubUI`: `fc65fd77f703349611fa90bf2128f2ea3379bb15` | `bevy_openusd`: `viewport::navigation::camera::*` framing & projection tests | `VERIFIED_AUTOMATED` |
| 13 | Gizmo sizes remain consistent across zoom and stream resolutions. | `bevy_openusd`: `db1b85914d75faba96bfadf1cd104075f73aba02`; `UsdHubUI`: `fc65fd77f703349611fa90bf2128f2ea3379bb15` | `bevy_openusd`: gizmo scale & projection tests | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (math/protocol verified; live DPI/WebRTC visual verification requires desktop session) |
| 14 | Crop and object sections coexist correctly. | `bevy_openusd`: `afca573094fb60981bb2d088efaf2d4942c502a2`; `UsdHubUI`: `482f110363fac864e87656f56abfb51733d65021` | `bevy_openusd`: `crop_tests`, `candidate_tests`, `mesh_bounds_tests` | `VERIFIED_AUTOMATED` |
| 15 | Section capping preserves valid solid cross-sections and hollow spaces. | `bevy_openusd`: `afca573094fb60981bb2d088efaf2d4942c502a2` | `bevy_openusd`: `cap_topology_tests` | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (cap topology verified; GPU stencil/material rendering requires GPU session) |
| 16 | Lighting override restores authored lighting when disabled. | `bevy_openusd`: `8156a536c15ad776043271050af1d8f1f5bcedec`; `UsdHubUI`: `483816e61c4bd988dada74f873430702b6f26c51` | `bevy_openusd`: `lighting_tests` | `VERIFIED_AUTOMATED` |
| 17 | Authored double-sided geometry remains visible. | `bevy_openusd`: `fd82feaa27dfb491ca9b4a10b7c5707c4ecebe58`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `bevy_openusd`: adaptive material & double-sided edge deduplication tests | `VERIFIED_AUTOMATED` |
| 18 | Off-screen GPU instances cast relevant shadows. | `bevy_openusd`: `fd82feaa27dfb491ca9b4a10b7c5707c4ecebe58` | `bevy_openusd`: `point_instancer_correctness`, shadow culling unit tests | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (ECS culling separation verified; live GPU shadow-map inspection requires GPU session) |
| 19 | Inspection transparency preserves original shadows. | `bevy_openusd`: `fd82feaa27dfb491ca9b4a10b7c5707c4ecebe58` | `bevy_openusd`: adaptive material & shadow preservation unit tests | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (material policy verified; live GPU shadow rendering requires GPU session) |
| 20 | Occlusion culling is enabled only on qualified pipelines. | `bevy_openusd`: `8156a536c15ad776043271050af1d8f1f5bcedec`, `09af0cfe2e09e6ce33003bc2b40de737741d82ac` | `bevy_openusd`: `occlusion_tests`, `viewport::rendering::solari::*` (`--features solari`) | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (pipeline gating & Solari suspension verified; live GPU Hi-Z/Solari requires hardware GPU) |

### 2.4 Importation and Runtime Source (Criteria 21–28)

| # | Functional Acceptance Criterion | Verified Commit(s) | Primary Automated Test Suites | Status & Honest Caveats |
| --- | --- | --- | --- | --- |
| 21 | Verified CAD formats and options are configurable. | `bevy_openusd`: `a124925c20fb9254d192e34c1cddc8a7af3e9146`, `095b6d79bcee01e2f2b4a3aa977eb24a425792f1`; `UsdHubUI`: `dc31448eecbba2746e873eb2d607f3f77d795f53`, `6544a145431d12e94bb79d8ccf5858f8a3877a7e` | `bevy_openusd`: `cad_config_tests`, `cad_process_tests`, `cad_artifact_tests`; `UsdHubUI`: converter installer & settings tests | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (managed config, EULA, Python venv & Job Object verified; real NVIDIA `usd-convert-cad` execution requires operator-installed wheelhouse) |
| 22 | Conversion failures cannot publish partial projects. | `bevy_openusd`: `a124925c20fb9254d192e34c1cddc8a7af3e9146` | `bevy_openusd`: `publication_recovery_tests`, `transaction_outcome_tests` | `VERIFIED_AUTOMATED` |
| 23 | Canonical USDA preserves the converted USD structure. | `bevy_openusd`: `a124925c20fb9254d192e34c1cddc8a7af3e9146`, `e261268cde3cbf40ba57d5d56f8508daec4850e6`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `bevy_openusd`: `source_format_equivalence`, `format_aware_layer_binding` | `VERIFIED_AUTOMATED` |
| 24 | USDC mirrors never become independent authoring destinations. | `bevy_openusd`: `e261268cde3cbf40ba57d5d56f8508daec4850e6`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `bevy_openusd`: `format_aware_layer_binding`, `usd_bevy::authoring` tests | `VERIFIED_AUTOMATED` |
| 25 | Stale and corrupted binary artifacts fall back to canonical USDA. | `bevy_openusd`: `09fdb490ea3d38ca32edd204f162e6a9311cba6c`, `d3c8a92093e283e9fb9d142f6cd65b115348f591`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `bevy_openusd`: `layer_mirror_tests`, `binary_backing_qualification_tests`, `format_aware_layer_binding` | `VERIFIED_AUTOMATED` |
| 26 | Saved uncommitted changes remain visible to `gix`. | `bevy_openusd`: `d3c8a92093e283e9fb9d142f6cd65b115348f591`, `77a565af1e8dac53d38369360c5aa8348bbb9cc9` | `bevy_openusd`: `git_materialization`, `project::versioning::commit::*` | `VERIFIED_AUTOMATED` |
| 27 | Cache regeneration cannot overwrite newer live edits. | `bevy_openusd`: `09fdb490ea3d38ca32edd204f162e6a9311cba6c`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `bevy_openusd`: `cache::warming::runtime_tests`, `generation_tests` | `VERIFIED_AUTOMATED` |
| 28 | USDC optimization demonstrates a measurable benefit before activation. | `bevy_openusd`: `8fa37aa8c1d26c4cfd7b0d75c0af62e9c82d3e36`, `f1bcc24ceaaa59843e036b8115387fcf072c003c` | `bevy_openusd`: `binary_backing_qualification_tests`, `source_format_baseline`, `binary_backing_qualification` | **`DISPOSITION_SAFE_FALLBACK`** — Measured benefit did not pass threshold; binary backing remains **`Disabled (CostPolicyExceeded)`** with canonical `.usda` active. |

### 2.5 Engineering and Semantic Comparison (Criteria 29–36)

| # | Functional Acceptance Criterion | Verified Commit(s) | Primary Automated Test Suites | Status & Honest Caveats |
| --- | --- | --- | --- | --- |
| 29 | Repeated normalization produces identical canonical output. | `bevy_openusd`: `5bce82a169a918e93035d16206a6ea7cb393d080` | `bevy_openusd`: `usd_semantic::profile_normalization_tests`, `profile_verification_tests` | `VERIFIED_AUTOMATED` |
| 30 | Repeated identical source import produces zero engineering changes. | `bevy_openusd`: `0d1c6088286f36157bcaaf035635dc4271be6151`, `5bce82a169a918e93035d16206a6ea7cb393d080`, `a9a9c5101b8e539cc1ccb92211a507dfc3babcb1` | `bevy_openusd`: `usd_semantic::profile_enrichment`, `usd_diff` typed comparison tests | `VERIFIED_AUTOMATED` (real linked `.rvt` multi-document exports and in-Revit rename/move pairs remain noted unobserved corpus gaps in `docs/source_export_identity_audit.md`) |
| 31 | Duplicate engineering identities are detected. | `bevy_openusd`: `0d1c6088286f36157bcaaf035635dc4271be6151`, `33239f2e52bf26d67867ec3b9b634b2081f97098` (extended by profile migration) | `bevy_openusd`: `source_export_audit`, `derived_semantic_extraction`, `profile_migration_tests` | `VERIFIED_AUTOMATED` |
| 32 | Instance changes are counted once regardless of affected mesh count. | `bevy_openusd`: `a9a9c5101b8e539cc1ccb92211a507dfc3babcb1`, `958e26f1e1e4e8448914ed1ce46fb4fbb7636dd7` | `bevy_openusd`: `usd_diff` engineering rollup tests | `VERIFIED_AUTOMATED` |
| 33 | Shared type changes propagate deduplicated impacts. | `bevy_openusd`: `958e26f1e1e4e8448914ed1ce46fb4fbb7636dd7` | `bevy_openusd`: `usd_diff` dependency-impact propagation tests | `VERIFIED_AUTOMATED` |
| 34 | Equivalent tessellation is distinguished from physical shape modification. | `bevy_openusd`: `958e26f1e1e4e8448914ed1ce46fb4fbb7636dd7` | `bevy_openusd`: `usd_diff` progressive geometry equivalence tests | `VERIFIED_AUTOMATED` |
| 35 | Temporal characteristics do not inflate modification counts. | `bevy_openusd`: `a9a9c5101b8e539cc1ccb92211a507dfc3babcb1` | `bevy_openusd`: `usd_diff` temporal qualifier tests | `VERIFIED_AUTOMATED` |
| 36 | Generic adoption enriches only authorized prim patterns. | `bevy_openusd`: `77e6e8d7804cd27506b84e62eee72b9db492b598`; `UsdHubUI`: `a8d96568e03ded164938b590b571a53e4681d682` | `bevy_openusd`: `generic_adoption_tests`, `usd_semantic::adoption_selector_tests`, `engineering_lifecycle_qualification`; `UsdHubUI`: `tests/ui/generic_adoption.spec.js` | `VERIFIED_AUTOMATED` |

### 2.6 Git and Source Synchronization (Criteria 37–44)

| # | Functional Acceptance Criterion | Verified Commit(s) | Primary Automated Test Suites | Status & Honest Caveats |
| --- | --- | --- | --- | --- |
| 37 | Scoped commits preserve all unselected changes. | `bevy_openusd`: `77a565af1e8dac53d38369360c5aa8348bbb9cc9`; `UsdHubUI`: `5900c88730c3f433833e2236a8dbc9cba1e86b26` | `bevy_openusd`: `commit::service_tests`, `engineering_lifecycle_qualification`; `UsdHubUI`: scoped commit UI specs | `VERIFIED_AUTOMATED` |
| 38 | Selected unsaved changes can be automatically saved before committing. | `bevy_openusd`: `77a565af1e8dac53d38369360c5aa8348bbb9cc9`; `UsdHubUI`: `5900c88730c3f433833e2236a8dbc9cba1e86b26` | `bevy_openusd`: `commit::service_tests` live auto-save tests | `VERIFIED_AUTOMATED` |
| 39 | Shared file conflicts require approval or block publication. | `bevy_openusd`: `77a565af1e8dac53d38369360c5aa8348bbb9cc9`; `UsdHubUI`: `5900c88730c3f433833e2236a8dbc9cba1e86b26` | `bevy_openusd`: `project_ownership_audit`, `commit::service_tests` scope expansion & conflict tests | `VERIFIED_AUTOMATED` |
| 40 | Non-conflicting source and Nemeton edits are preserved. | `bevy_openusd`: `2577df97148ca6351cba65b0d15d31379d6f850b`; `UsdHubUI`: `98b3c98a71c97987e70d59281cc700847a86fb63` | `bevy_openusd`: `reimport_tests`, `engineering_lifecycle_qualification` | `VERIFIED_AUTOMATED` |
| 41 | Conflicting source changes require explicit resolution. | `bevy_openusd`: `2577df97148ca6351cba65b0d15d31379d6f850b`; `UsdHubUI`: `98b3c98a71c97987e70d59281cc700847a86fb63` | `bevy_openusd`: `reimport_tests`, branch merge conflict tests; `UsdHubUI`: reimport/merge E2E specs | `VERIFIED_AUTOMATED` |
| 42 | Branch switching restores the correct source baseline. | `bevy_openusd`: `2577df97148ca6351cba65b0d15d31379d6f850b` (reimport & profile migration lifecycle verified in working tree) | `bevy_openusd`: `reimport_tests`, `engineering_lifecycle_qualification` | `VERIFIED_AUTOMATED` |
| 43 | Profile migration does not create artificial engineering changes. | Implemented in active profile-migration engine (`usd_semantic`, `usd_diff`, `ProjectApplicationService`, `UsdHubUI` modal & host) | `bevy_openusd`: `usd_semantic::profile_migration`, `usd_diff::profile_migration_diff`, `profile_migration_tests`, `engineering_lifecycle_qualification`; `UsdHubUI`: `profile_migration_tests`, `tests/ui/profile_migration.spec.js` | `VERIFIED_AUTOMATED` |
| 44 | Historical inspection and viewport presentation leave authoritative USD unchanged. | `bevy_openusd`: `a48a29e7f1edc8b8ecdc8e3d6c676c75695b48af`, `5ddec1f631c912e9e4be0f9ebcc41caff335c428`; `UsdHubUI`: `a1c61a3802de2f8ce7e08218eecc1ffe75991378`, `3438796e0012e19d0ef3871ee046551190edb58f` | `bevy_openusd`: `graph_comparison_tests`, `comparison_presentation`, `engineering_lifecycle_qualification`; `UsdHubUI`: `commits_and_changes.spec.js` | `VERIFIED_PARTIAL_HARDWARE_RUNTIME` (headless working-tree & `.git/index` byte-invariance verified; live GPU ghost rendering & Solari raster fallback require interactive GPU session) |

---

## 3. Explicit Remaining Hardware, Runtime, and Corpus Limitations

1. **Binary Source Backing Policy:** Runtime USDC binary backing remains intentionally **`Disabled (CostPolicyExceeded)`**; canonical `.usda` remains the persistent and runtime authoring authority, and live backing rebind is not enabled.
2. **Deferred GPU Rendering Optimizations:** Ordinary/native repeated USD mesh instancing beyond `PointInstancer` and per-object GPU state storage buffers remain deferred pending real-scene GPU profiling; optional GPU allocator/meshlet/metis experiments were not executed; native Windows WebView2 shared-buffer bulk IPC defaults safely to `LegacyOnly`.
3. **Interactive Hardware & Desktop Runtime Checks:** Live GPU rendering (Solari `--features solari`, shadow-map visual checks, stencil section caps, translucent comparison ghosts), live WebView2 `PostSharedBufferToScript` benchmarks, native OS file-picker cancel/browse flows, and interactive release-dev/packaged desktop ordinary-close flush checks require an interactive desktop GPU session beyond headless automated CI.
4. **Revit Export Corpus Boundaries:** As documented in `docs/source_export_identity_audit.md`, real linked `.rvt` multi-document exports, in-Revit element rename/reparent/move pairs, and operator-installed `usd-convert-cad` wheelhouse runs remain environment-bound outside deterministic sanitized fixtures.
