use std::collections::BTreeMap;

use project_protocol::{
    ChangeCategory, ChangeCategorySet, ChangePresence, CommitGraphEntry, CommitGraphPagination,
    CommitGraphParentRef, CommitGraphRef, CommitGraphRefKind, CommitGraphRequest,
    CommitGraphResponse, CommitScopeApprovalBinding, CommitScopeChangeStatus, CommitScopeConflict,
    CommitScopeExpansionReason, CommitScopeFileEntry, CommitScopeFileKind,
    CommitScopeNodeSelection, CommitScopePreview, CommitScopePreviewRequest,
    ComparisonAvailability, ComparisonIdentity, ComparisonSummary, DEFAULT_COMMIT_GRAPH_PAGE_SIZE,
    MAX_COMMIT_GRAPH_PAGE_SIZE, PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
    PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, PROJECT_WRITE_PROTOCOL_VERSION, PresenceCounts,
    ProjectBranchCreateRequest, ProjectBranchDeleteRequest, ProjectBranchMutationResponse,
    ProjectWriteCommand, ProjectWriteErrorCode, ProjectWriteReply, ProjectWriteRequest,
    ProjectWriteResponse, RevisionComparisonRequest, RevisionComparisonResponse,
    RevisionComparisonTarget, ScopedCommitOutcome, ScopedCommitRequest, SemanticComparisonResult,
    WorkingTreePersistenceStatus, WorkingTreeRowSummary, WorkingTreeState,
};
use usd_model::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, ComparisonRecipe,
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, GeometryEquivalenceConfig,
    HashDigest,
};
use usd_project::{
    BranchSummary, CommitSummary, ModelId, ProjectCapabilities, ProjectContentCounts, ProjectId,
    ProjectIssueSummary, ProjectPeopleSummary, ProjectRoot, ProjectSummary, RepositorySummary,
    RevisionSummary, SceneId, SceneMemberId,
};

#[test]
fn commit_graph_request_and_response_round_trip_with_working_tree_and_unloaded_parents() {
    let project_id = ProjectId::new_v4();
    let request = CommitGraphRequest {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        branch: Some("main".to_owned()),
        cursor: None,
        page_size: DEFAULT_COMMIT_GRAPH_PAGE_SIZE,
        query_generation: 3,
    };

    let encoded_request = serde_json::to_string(&request).expect("serialize commit graph request");
    let decoded_request: CommitGraphRequest =
        serde_json::from_str(&encoded_request).expect("deserialize commit graph request");
    assert_eq!(decoded_request, request);
    assert!(DEFAULT_COMMIT_GRAPH_PAGE_SIZE <= MAX_COMMIT_GRAPH_PAGE_SIZE);

    let mut summary = ComparisonSummary::default();
    summary.instances.record(ChangePresence::Modified);
    let mut categories = ChangeCategorySet::empty();
    categories.insert(ChangeCategory::Geometry);
    categories.insert(ChangeCategory::Properties);
    summary
        .instance_categories
        .record_categories(categories, true);

    let working_tree = WorkingTreeRowSummary {
        project_id,
        branch: Some("main".to_owned()),
        head_commit_id: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
        state: WorkingTreeState::DirtyAndUnsaved,
        has_unsaved_edits: true,
        staged_path_count: 1,
        unstaged_path_count: 2,
        untracked_path_count: 1,
        comparison_summary: Some(summary.clone()),
        comparison_availability: ComparisonAvailability::Ready,
    };

    let response = CommitGraphResponse {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        branch: Some("main".to_owned()),
        query_generation: 3,
        head_commit_id: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
        working_tree: Some(working_tree),
        entries: vec![
            CommitGraphEntry {
                commit_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                short_hash: "aaaaaaa".to_owned(),
                message: "Merge structural frame revision".to_owned(),
                author: "Alex Rivera".to_owned(),
                timestamp_label: "2026-04-01 10:15".to_owned(),
                chronology_epoch_secs: 1_775_038_500,
                refs: vec![
                    CommitGraphRef {
                        kind: CommitGraphRefKind::Head,
                        name: "HEAD".to_owned(),
                    },
                    CommitGraphRef {
                        kind: CommitGraphRefKind::Branch,
                        name: "main".to_owned(),
                    },
                    CommitGraphRef {
                        kind: CommitGraphRefKind::Tag,
                        name: "v1.0".to_owned(),
                    },
                ],
                parents: vec![
                    CommitGraphParentRef {
                        commit_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                        loaded_in_page: true,
                    },
                    CommitGraphParentRef {
                        commit_id: "cccccccccccccccccccccccccccccccccccccccc".to_owned(),
                        loaded_in_page: false,
                    },
                ],
                default_baseline_commit_id: Some(
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                ),
                comparison_summary: Some(summary),
                comparison_availability: ComparisonAvailability::Ready,
            },
            CommitGraphEntry {
                commit_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                short_hash: "bbbbbbb".to_owned(),
                message: "Initial project tree".to_owned(),
                author: "Alex Rivera".to_owned(),
                timestamp_label: "2026-04-01 09:00".to_owned(),
                chronology_epoch_secs: 1_775_034_000,
                refs: Vec::new(),
                parents: Vec::new(),
                default_baseline_commit_id: None,
                comparison_summary: None,
                comparison_availability: ComparisonAvailability::Unavailable {
                    reason: "Root commit has no baseline parent".to_owned(),
                },
            },
        ],
        pagination: CommitGraphPagination {
            next_cursor: Some("cursor:page-2".to_owned()),
            has_more: true,
            total_loaded: 2,
            unloaded_parent_ids: vec!["cccccccccccccccccccccccccccccccccccccccc".to_owned()],
        },
    };

    let encoded_response =
        serde_json::to_string(&response).expect("serialize commit graph response");
    assert!(encoded_response.contains("\"dirty_and_unsaved\""));
    assert!(encoded_response.contains("\"loaded_in_page\":false"));
    assert!(encoded_response.contains("\"kind\":\"unavailable\""));

    let decoded_response: CommitGraphResponse =
        serde_json::from_str(&encoded_response).expect("deserialize commit graph response");
    assert_eq!(decoded_response, response);
}

#[test]
fn revision_comparison_request_and_response_round_trip_with_semantic_result() {
    let project_id = ProjectId::new_v4();
    let baseline = RevisionComparisonTarget::Commit {
        commit_id: "1111111111111111111111111111111111111111".to_owned(),
    };
    let target = RevisionComparisonTarget::WorkingTree {
        project_id,
        head_commit_id: Some("2222222222222222222222222222222222222222".to_owned()),
    };

    let request = RevisionComparisonRequest {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        baseline: baseline.clone(),
        target: target.clone(),
        query_generation: 9,
    };
    let encoded_request =
        serde_json::to_string(&request).expect("serialize revision comparison request");
    let decoded_request: RevisionComparisonRequest =
        serde_json::from_str(&encoded_request).expect("deserialize revision comparison request");
    assert_eq!(decoded_request, request);

    let recipe = ComparisonRecipe {
        engine_recipe_version: COMPARISON_ENGINE_RECIPE_VERSION,
        schema_version: COMPARISON_RESULT_SCHEMA_VERSION,
        profile_id: Some("ifc-core".to_owned()),
        profile_version: Some("1.0".to_owned()),
        profile_hash: Some(HashDigest::new([0xaa; 32])),
        semantic_config_hash: HashDigest::new([0xbb; 32]),
        extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
        derived_index_schema_version: DERIVED_INDEX_SCHEMA_VERSION,
        geometry: GeometryEquivalenceConfig::default(),
        collect_field_details: true,
        include_representation_order_changes: false,
    };
    let identity = ComparisonIdentity {
        baseline_index_id: HashDigest::new([0x11; 32]),
        target_index_id: HashDigest::new([0x22; 32]),
        baseline_source_proof_hash: HashDigest::new([0x33; 32]),
        target_source_proof_hash: HashDigest::new([0x44; 32]),
        baseline_revision_id: "1111111111111111111111111111111111111111".to_owned(),
        target_revision_id: "working-tree:2222222222222222222222222222222222222222".to_owned(),
        baseline_is_dirty_working: false,
        target_is_dirty_working: true,
        recipe,
    };
    let result = SemanticComparisonResult {
        identity,
        summary: ComparisonSummary {
            instances: PresenceCounts {
                created: 1,
                deleted: 0,
                modified: 2,
                unchanged: 10,
            },
            ..ComparisonSummary::default()
        },
        engineering_instances: Vec::new(),
        engineering_types: Vec::new(),
        shared_materials: Vec::new(),
        stage_and_layer_changes: Vec::new(),
        generic_technical_changes: Vec::new(),
        technical_changes: Vec::new(),
        geometry_evaluations: Vec::new(),
        impacted_occurrences: Vec::new(),
        uncertain_impacts: Vec::new(),
        diagnostics: Vec::new(),
        fast_path_unchanged: false,
        profile_migration: None,
    };

    let working_tree_persistence = WorkingTreePersistenceStatus {
        state: WorkingTreeState::DirtyAndUnsaved,
        has_unsaved_edits: true,
        staged_path_count: 1,
        unstaged_path_count: 2,
        untracked_path_count: 3,
    };
    let response = RevisionComparisonResponse {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        query_generation: 9,
        comparison_id: "cmp:1111111111111111111111111111111111111111..working-tree".to_owned(),
        baseline: baseline.clone(),
        target: target.clone(),
        available_baselines: vec![RevisionComparisonTarget::Empty, baseline.clone()],
        working_tree_persistence: Some(working_tree_persistence.clone()),
        result: result.clone(),
    };

    let encoded_response =
        serde_json::to_string(&response).expect("serialize revision comparison response");
    assert!(encoded_response.contains("\"kind\":\"working_tree\""));
    assert!(encoded_response.contains("\"kind\":\"empty\""));
    assert!(encoded_response.contains("\"comparison_id\":"));
    assert!(encoded_response.contains("\"working_tree_persistence\":"));
    let decoded_response: RevisionComparisonResponse =
        serde_json::from_str(&encoded_response).expect("deserialize revision comparison response");
    assert_eq!(decoded_response, response);
    assert_eq!(
        decoded_response.working_tree_persistence,
        Some(working_tree_persistence)
    );

    let encoded_empty = serde_json::to_string(&RevisionComparisonTarget::Empty)
        .expect("serialize empty comparison target");
    assert_eq!(encoded_empty, "{\"kind\":\"empty\"}");
    let decoded_empty: RevisionComparisonTarget =
        serde_json::from_str(&encoded_empty).expect("deserialize empty comparison target");
    assert_eq!(decoded_empty, RevisionComparisonTarget::Empty);

    let legacy_response_json = serde_json::json!({
        "protocol_version": PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        "project_id": project_id,
        "query_generation": 9,
        "baseline": baseline,
        "target": target,
        "available_baselines": [baseline],
        "result": result,
    });
    let decoded_legacy: RevisionComparisonResponse =
        serde_json::from_value(legacy_response_json).expect("deserialize legacy comparison reply");
    assert_eq!(decoded_legacy.protocol_version, 1);
    assert_eq!(decoded_legacy.comparison_id, "");
    assert_eq!(decoded_legacy.working_tree_persistence, None);
    assert_eq!(decoded_legacy.result, result);
}

#[test]
fn commit_scope_preview_request_and_response_round_trip() {
    let project_id = ProjectId::new_v4();
    let scene_id = SceneId::new_v4();
    let model_id = ModelId::new_v4();
    let placement_id = SceneMemberId::new_v4();

    let selected_nodes = vec![
        CommitScopeNodeSelection::Project { project_id },
        CommitScopeNodeSelection::Scene { scene_id },
        CommitScopeNodeSelection::Model { model_id },
        CommitScopeNodeSelection::SceneMember {
            scene_id,
            placement_id,
        },
    ];

    let request = CommitScopePreviewRequest {
        protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
        project_id,
        selected_nodes: selected_nodes.clone(),
        query_generation: 5,
    };
    let encoded_request =
        serde_json::to_string(&request).expect("serialize commit scope preview request");
    let decoded_request: CommitScopePreviewRequest =
        serde_json::from_str(&encoded_request).expect("deserialize commit scope preview request");
    assert_eq!(decoded_request, request);

    let preview = CommitScopePreview {
        protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
        selected_nodes,
        files: vec![
            CommitScopeFileEntry {
                relative_path: "scenes/main.usda".to_owned(),
                kind: CommitScopeFileKind::CanonicalScene,
                status: CommitScopeChangeStatus::Modified,
                requires_auto_save: true,
                expanded_from_selection: false,
                expansion_reason: None,
            },
            CommitScopeFileEntry {
                relative_path: "models/beam.usdc".to_owned(),
                kind: CommitScopeFileKind::SharedDependency,
                status: CommitScopeChangeStatus::Renamed {
                    from_path: "models/beam_old.usdc".to_owned(),
                },
                requires_auto_save: false,
                expanded_from_selection: true,
                expansion_reason: Some(CommitScopeExpansionReason::SharedModelDependency),
            },
        ],
        unsaved_live_scopes: vec!["scenes/main.usda".to_owned()],
        expansion_reasons: vec![
            CommitScopeExpansionReason::SharedModelDependency,
            CommitScopeExpansionReason::UnsavedLiveEdits,
        ],
        conflicts: vec![CommitScopeConflict {
            relative_path: "project.usdhub.json".to_owned(),
            reason: "Manifest references an unselected newly imported model".to_owned(),
            requires_explicit_expansion: true,
        }],
        unselected_preserved_count: 3,
        approval_binding: CommitScopeApprovalBinding {
            project_id,
            branch: Some("main".to_owned()),
            head_commit_id: Some("dddddddddddddddddddddddddddddddddddddddd".to_owned()),
            index_fingerprint: "idx:abc123".to_owned(),
            scope_fingerprint: "scope:def456".to_owned(),
            manifest_generation: 12,
            live_revisions: BTreeMap::from([(scene_id.to_string(), 7)]),
            file_hashes: BTreeMap::from([
                ("scenes/main.usda".to_owned(), "0123456789abcdef".to_owned()),
                ("models/removed.usdc".to_owned(), "deleted".to_owned()),
            ]),
        },
        can_publish: false,
        blocked_reason: Some("Resolve explicit scope expansion conflict first".to_owned()),
    };

    let encoded_preview = serde_json::to_string(&preview).expect("serialize commit scope preview");
    assert!(encoded_preview.contains("\"kind\":\"scene_member\""));
    assert!(encoded_preview.contains("\"kind\":\"renamed\""));
    assert!(encoded_preview.contains("\"shared_model_dependency\""));

    let decoded_preview: CommitScopePreview =
        serde_json::from_str(&encoded_preview).expect("deserialize commit scope preview");
    assert_eq!(decoded_preview, preview);
}

fn sample_repository_summary(branch_name: &str, head_id: &str) -> RepositorySummary {
    let revision = RevisionSummary {
        id: head_id.to_owned(),
    };
    RepositorySummary {
        active_branch: Some(branch_name.to_owned()),
        branches: vec![BranchSummary {
            name: branch_name.to_owned(),
            tip: revision.clone(),
            is_current: true,
        }],
        dirty: false,
        head: Some(revision.clone()),
        latest_commit: Some(CommitSummary {
            revision,
            subject: "Commit scoped scene update".to_owned(),
            author: "Alex Rivera".to_owned(),
            authored_at_seconds: 1_775_038_500,
        }),
    }
}

fn sample_project_summary(project_id: ProjectId, repository: RepositorySummary) -> ProjectSummary {
    ProjectSummary {
        id: project_id,
        name: "Structural Campus".to_owned(),
        root: ProjectRoot::Empty,
        repository,
        counts: ProjectContentCounts::default(),
        issues: ProjectIssueSummary::default(),
        people: ProjectPeopleSummary::default(),
        capabilities: ProjectCapabilities::default(),
    }
}

#[test]
fn commit_scope_approval_binding_defaults_optional_maps_when_omitted_from_json() {
    let project_id = ProjectId::new_v4();
    let legacy_json = serde_json::json!({
        "project_id": project_id,
        "branch": "main",
        "head_commit_id": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "index_fingerprint": "idx:legacy",
        "scope_fingerprint": "scope:legacy",
        "manifest_generation": 4
    });

    let decoded: CommitScopeApprovalBinding =
        serde_json::from_value(legacy_json).expect("deserialize legacy approval binding");
    assert_eq!(decoded.project_id, project_id);
    assert_eq!(decoded.branch.as_deref(), Some("main"));
    assert_eq!(
        decoded.head_commit_id.as_deref(),
        Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
    );
    assert_eq!(decoded.index_fingerprint, "idx:legacy");
    assert_eq!(decoded.scope_fingerprint, "scope:legacy");
    assert_eq!(decoded.manifest_generation, 4);
    assert!(decoded.live_revisions.is_empty());
    assert!(decoded.file_hashes.is_empty());
}

#[test]
fn scoped_commit_request_and_outcomes_round_trip() {
    assert_eq!(PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, 1);

    let project_id = ProjectId::new_v4();
    let scene_id = SceneId::new_v4();
    let request = ScopedCommitRequest {
        protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
        project_id,
        selected_nodes: vec![CommitScopeNodeSelection::Scene { scene_id }],
        approved_paths: vec![
            "project.usdhub.json".to_owned(),
            "scenes/main.usda".to_owned(),
        ],
        accepted_expansion_reasons: vec![
            CommitScopeExpansionReason::ManifestSynchronization,
            CommitScopeExpansionReason::UnsavedLiveEdits,
        ],
        approval_binding: CommitScopeApprovalBinding {
            project_id,
            branch: Some("main".to_owned()),
            head_commit_id: Some("1111111111111111111111111111111111111111".to_owned()),
            index_fingerprint: "idx:001".to_owned(),
            scope_fingerprint: "scope:001".to_owned(),
            manifest_generation: 8,
            live_revisions: BTreeMap::from([(scene_id.to_string(), 3)]),
            file_hashes: BTreeMap::from([
                ("project.usdhub.json".to_owned(), "aaaa1111".to_owned()),
                ("scenes/main.usda".to_owned(), "bbbb2222".to_owned()),
            ]),
        },
        message: "Publish structural framing edits".to_owned(),
    };

    let encoded_request = serde_json::to_string(&request).expect("serialize scoped commit request");
    let decoded_request: ScopedCommitRequest =
        serde_json::from_str(&encoded_request).expect("deserialize scoped commit request");
    assert_eq!(decoded_request, request);

    let revision = RevisionSummary {
        id: "2222222222222222222222222222222222222222".to_owned(),
    };
    let repository = sample_repository_summary("main", &revision.id);
    let project = sample_project_summary(project_id, repository.clone());

    let completed = ScopedCommitOutcome::Completed {
        project: project.clone(),
        repository: repository.clone(),
        revision: revision.clone(),
        changed_paths: vec!["scenes/main.usda".to_owned()],
        auto_saved_paths: vec!["scenes/main.usda".to_owned()],
        remaining_dirty: true,
    };
    let encoded_completed =
        serde_json::to_string(&completed).expect("serialize completed scoped commit outcome");
    assert!(encoded_completed.contains("\"kind\":\"completed\""));
    let decoded_completed: ScopedCommitOutcome = serde_json::from_str(&encoded_completed)
        .expect("deserialize completed scoped commit outcome");
    assert_eq!(decoded_completed, completed);

    let blocked = ScopedCommitOutcome::Blocked {
        code: ProjectWriteErrorCode::StaleApproval,
        reason: "Working tree changed since scope preview".to_owned(),
        saved_paths: vec!["scenes/main.usda".to_owned()],
    };
    let encoded_blocked =
        serde_json::to_string(&blocked).expect("serialize blocked scoped commit outcome");
    assert!(encoded_blocked.contains("\"kind\":\"blocked\""));
    assert!(encoded_blocked.contains("\"stale_approval\""));
    let decoded_blocked: ScopedCommitOutcome =
        serde_json::from_str(&encoded_blocked).expect("deserialize blocked scoped commit outcome");
    assert_eq!(decoded_blocked, blocked);

    let incomplete_with_summaries = ScopedCommitOutcome::CommittedIncomplete {
        revision: revision.clone(),
        changed_paths: vec!["scenes/main.usda".to_owned()],
        auto_saved_paths: vec!["scenes/main.usda".to_owned()],
        recovery_reason: "Post-commit live state reconciliation failed".to_owned(),
        project: Some(project),
        repository: Some(repository),
    };
    let encoded_incomplete = serde_json::to_string(&incomplete_with_summaries)
        .expect("serialize committed incomplete outcome with summaries");
    assert!(encoded_incomplete.contains("\"kind\":\"committed_incomplete\""));
    let decoded_incomplete: ScopedCommitOutcome = serde_json::from_str(&encoded_incomplete)
        .expect("deserialize committed incomplete outcome with summaries");
    assert_eq!(decoded_incomplete, incomplete_with_summaries);

    let incomplete_without_summaries = ScopedCommitOutcome::CommittedIncomplete {
        revision,
        changed_paths: vec!["scenes/main.usda".to_owned()],
        auto_saved_paths: Vec::new(),
        recovery_reason: "Repository summary refresh unavailable".to_owned(),
        project: None,
        repository: None,
    };
    let encoded_minimal = serde_json::to_string(&incomplete_without_summaries)
        .expect("serialize committed incomplete outcome without summaries");
    assert!(encoded_minimal.contains("\"kind\":\"committed_incomplete\""));
    let decoded_minimal: ScopedCommitOutcome = serde_json::from_str(&encoded_minimal)
        .expect("deserialize committed incomplete outcome without summaries");
    assert_eq!(decoded_minimal, incomplete_without_summaries);

    let scoped_error_codes = [
        (
            ProjectWriteErrorCode::ConflictedIndex,
            "\"conflicted_index\"",
        ),
        (ProjectWriteErrorCode::StaleApproval, "\"stale_approval\""),
        (
            ProjectWriteErrorCode::UnapprovedScopeExpansion,
            "\"unapproved_scope_expansion\"",
        ),
        (ProjectWriteErrorCode::ScopeBlocked, "\"scope_blocked\""),
    ];
    for (code, expected_wire) in scoped_error_codes {
        let encoded_code = serde_json::to_string(&code).expect("serialize scoped error code");
        assert_eq!(encoded_code, expected_wire);
        let decoded_code: ProjectWriteErrorCode =
            serde_json::from_str(&encoded_code).expect("deserialize scoped error code");
        assert_eq!(decoded_code, code);
    }
}

#[test]
fn local_branch_create_and_delete_write_contracts_round_trip() {
    assert_eq!(PROJECT_WRITE_PROTOCOL_VERSION, 7);

    let project_id = ProjectId::new_v4();
    let create_command = ProjectWriteCommand::new(ProjectWriteRequest::CreateBranch(
        ProjectBranchCreateRequest {
            project_id,
            branch_name: "feature/framing".to_owned(),
        },
    ));
    create_command
        .validate()
        .expect("create branch command should match write protocol version");
    let encoded_create =
        serde_json::to_string(&create_command).expect("serialize create branch command");
    let decoded_create: ProjectWriteCommand =
        serde_json::from_str(&encoded_create).expect("deserialize create branch command");
    assert_eq!(decoded_create, create_command);

    let delete_command = ProjectWriteCommand::new(ProjectWriteRequest::DeleteBranch(
        ProjectBranchDeleteRequest {
            project_id,
            branch_name: "feature/framing".to_owned(),
        },
    ));
    delete_command
        .validate()
        .expect("delete branch command should match write protocol version");
    let encoded_delete =
        serde_json::to_string(&delete_command).expect("serialize delete branch command");
    let decoded_delete: ProjectWriteCommand =
        serde_json::from_str(&encoded_delete).expect("deserialize delete branch command");
    assert_eq!(decoded_delete, delete_command);

    let repository = sample_repository_summary("main", "3333333333333333333333333333333333333333");
    let created_reply = ProjectWriteReply::success(ProjectWriteResponse::BranchCreated(
        ProjectBranchMutationResponse {
            project_id,
            branch_name: "feature/framing".to_owned(),
            repository: repository.clone(),
        },
    ));
    let encoded_created =
        serde_json::to_string(&created_reply).expect("serialize branch created reply");
    let decoded_created: ProjectWriteReply =
        serde_json::from_str(&encoded_created).expect("deserialize branch created reply");
    assert_eq!(decoded_created, created_reply);

    let deleted_reply = ProjectWriteReply::success(ProjectWriteResponse::BranchDeleted(
        ProjectBranchMutationResponse {
            project_id,
            branch_name: "feature/framing".to_owned(),
            repository,
        },
    ));
    let encoded_deleted =
        serde_json::to_string(&deleted_reply).expect("serialize branch deleted reply");
    let decoded_deleted: ProjectWriteReply =
        serde_json::from_str(&encoded_deleted).expect("deserialize branch deleted reply");
    assert_eq!(decoded_deleted, deleted_reply);

    let branch_error_codes = [
        (
            ProjectWriteErrorCode::BranchAlreadyExists,
            "\"branch_already_exists\"",
        ),
        (
            ProjectWriteErrorCode::CannotDeleteCurrentBranch,
            "\"cannot_delete_current_branch\"",
        ),
    ];
    for (code, expected_wire) in branch_error_codes {
        let encoded_code = serde_json::to_string(&code).expect("serialize branch error code");
        assert_eq!(encoded_code, expected_wire);
        let decoded_code: ProjectWriteErrorCode =
            serde_json::from_str(&encoded_code).expect("deserialize branch error code");
        assert_eq!(decoded_code, code);
    }
}
