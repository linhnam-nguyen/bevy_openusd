use project_protocol::{
    ChangeCategory, ChangeCategorySet, ChangePresence, CommitGraphEntry, CommitGraphPagination,
    CommitGraphParentRef, CommitGraphRef, CommitGraphRefKind, CommitGraphRequest,
    CommitGraphResponse, CommitScopeApprovalBinding, CommitScopeChangeStatus, CommitScopeConflict,
    CommitScopeExpansionReason, CommitScopeFileEntry, CommitScopeFileKind,
    CommitScopeNodeSelection, CommitScopePreview, CommitScopePreviewRequest,
    ComparisonAvailability, ComparisonIdentity, ComparisonSummary, DEFAULT_COMMIT_GRAPH_PAGE_SIZE,
    MAX_COMMIT_GRAPH_PAGE_SIZE, PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
    PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, PresenceCounts, RevisionComparisonRequest,
    RevisionComparisonResponse, RevisionComparisonTarget, SemanticComparisonResult,
    WorkingTreeRowSummary, WorkingTreeState,
};
use usd_model::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, ComparisonRecipe,
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, GeometryEquivalenceConfig,
    HashDigest,
};
use usd_project::{ModelId, ProjectId, SceneId, SceneMemberId};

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
    };

    let response = RevisionComparisonResponse {
        protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
        project_id,
        query_generation: 9,
        baseline: baseline.clone(),
        target,
        available_baselines: vec![baseline],
        result,
    };

    let encoded_response =
        serde_json::to_string(&response).expect("serialize revision comparison response");
    assert!(encoded_response.contains("\"kind\":\"working_tree\""));
    let decoded_response: RevisionComparisonResponse =
        serde_json::from_str(&encoded_response).expect("deserialize revision comparison response");
    assert_eq!(decoded_response, response);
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
