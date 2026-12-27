use std::collections::BTreeMap;

use project_protocol::{
    BranchMergeBinding, BranchMergeConfirmRequest, BranchMergeConflictChoice,
    BranchMergeConflictItem, BranchMergeConflictKind, BranchMergeConflictResolution,
    BranchMergeOutcome, BranchMergePreview, BranchMergePreviewRequest, BranchMergePreviewStatus,
    ComparisonIdentity, ComparisonSummary, LocalSelectionToken,
    PROJECT_BRANCH_MERGE_PROTOCOL_VERSION, PROJECT_REIMPORT_PROTOCOL_VERSION, PresenceCounts,
    ProjectWriteErrorCode, ReimportApprovalBinding, ReimportConfirmOutcome, ReimportConfirmRequest,
    ReimportConflictChoice, ReimportConflictItem, ReimportConflictKind, ReimportConflictResolution,
    ReimportPlan, ReimportPlanRequest, ReimportPlanStatus, SemanticComparisonResult,
};
use usd_model::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, ComparisonRecipe,
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, GeometryEquivalenceConfig,
    HashDigest,
};
use usd_project::{
    BranchSummary, CommitSummary, ModelId, ModelSourceKind, ModelSourceSummary,
    ProjectCapabilities, ProjectContentCounts, ProjectContentNode, ProjectId, ProjectIssueSummary,
    ProjectPeopleSummary, ProjectRoot, ProjectSummary, RepositorySummary, RevisionSummary, SceneId,
};

fn sample_repository_summary(branch: &str, head_id: &str) -> RepositorySummary {
    let revision = RevisionSummary {
        id: head_id.to_owned(),
    };
    RepositorySummary {
        active_branch: Some(branch.to_owned()),
        branches: vec![BranchSummary {
            name: branch.to_owned(),
            tip: revision.clone(),
            is_current: true,
        }],
        dirty: false,
        head: Some(revision.clone()),
        latest_commit: Some(CommitSummary {
            revision,
            subject: "Commit summary".to_owned(),
            author: "Alex Rivera".to_owned(),
            authored_at_seconds: 1_775_040_000,
        }),
    }
}

fn sample_project_summary(project_id: ProjectId, repository: RepositorySummary) -> ProjectSummary {
    ProjectSummary {
        id: project_id,
        name: "Contract Test Project".to_owned(),
        root: ProjectRoot::Scene(SceneId::new_v4()),
        repository,
        counts: ProjectContentCounts {
            scenes: 1,
            models: 1,
            scene_placements: 0,
            model_placements: 1,
        },
        issues: ProjectIssueSummary::default(),
        people: ProjectPeopleSummary::default(),
        capabilities: ProjectCapabilities {
            can_create_scene: true,
            can_import_scene: true,
            can_import_model: true,
            can_switch_branch: true,
            can_commit: true,
        },
    }
}

fn sample_comparison_result(baseline_rev: &str, target_rev: &str) -> SemanticComparisonResult {
    let recipe = ComparisonRecipe {
        engine_recipe_version: COMPARISON_ENGINE_RECIPE_VERSION,
        schema_version: COMPARISON_RESULT_SCHEMA_VERSION,
        profile_id: Some("revit-default".to_owned()),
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
        baseline_revision_id: baseline_rev.to_owned(),
        target_revision_id: target_rev.to_owned(),
        baseline_is_dirty_working: false,
        target_is_dirty_working: false,
        recipe,
    };
    SemanticComparisonResult {
        identity,
        summary: ComparisonSummary {
            instances: PresenceCounts {
                created: 1,
                deleted: 0,
                modified: 2,
                unchanged: 5,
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
    }
}

#[test]
fn reimport_and_merge_write_error_codes_serialize_with_stable_snake_case() {
    let cases = [
        (
            ProjectWriteErrorCode::MissingSourceBaseline,
            "\"missing_source_baseline\"",
        ),
        (
            ProjectWriteErrorCode::SourceBaselineUnavailable,
            "\"source_baseline_unavailable\"",
        ),
        (
            ProjectWriteErrorCode::ReimportConflict,
            "\"reimport_conflict\"",
        ),
        (
            ProjectWriteErrorCode::ReimportStalePlan,
            "\"reimport_stale_plan\"",
        ),
        (
            ProjectWriteErrorCode::SourceDocumentMismatch,
            "\"source_document_mismatch\"",
        ),
        (ProjectWriteErrorCode::MergeConflict, "\"merge_conflict\""),
        (
            ProjectWriteErrorCode::MergeValidationFailed,
            "\"merge_validation_failed\"",
        ),
        (
            ProjectWriteErrorCode::MergeUnrelatedHistories,
            "\"merge_unrelated_histories\"",
        ),
    ];

    for (code, expected_json) in cases {
        let encoded = serde_json::to_string(&code).expect("serialize ProjectWriteErrorCode");
        assert_eq!(encoded, expected_json);
        let decoded: ProjectWriteErrorCode =
            serde_json::from_str(&encoded).expect("deserialize ProjectWriteErrorCode");
        assert_eq!(decoded, code);
    }
}

#[test]
fn reimport_conflict_enums_and_item_round_trip_and_default_compat() {
    let kind_cases = [
        (
            ReimportConflictKind::FieldBothModified,
            "\"field_both_modified\"",
        ),
        (
            ReimportConflictKind::DeleteModifyLocalDeleted,
            "\"delete_modify_local_deleted\"",
        ),
        (
            ReimportConflictKind::DeleteModifySourceDeleted,
            "\"delete_modify_source_deleted\"",
        ),
        (
            ReimportConflictKind::CreateCollision,
            "\"create_collision\"",
        ),
        (
            ReimportConflictKind::PathRenameOrReparent,
            "\"path_rename_or_reparent\"",
        ),
        (
            ReimportConflictKind::TypeOrRelationshipConflict,
            "\"type_or_relationship_conflict\"",
        ),
        (
            ReimportConflictKind::CompositionOrOrderingConflict,
            "\"composition_or_ordering_conflict\"",
        ),
        (
            ReimportConflictKind::UncertainGeometry,
            "\"uncertain_geometry\"",
        ),
        (
            ReimportConflictKind::AmbiguousIdentity,
            "\"ambiguous_identity\"",
        ),
        (
            ReimportConflictKind::UnsupportedLayerStructure,
            "\"unsupported_layer_structure\"",
        ),
    ];
    for (kind, expected_json) in kind_cases {
        let encoded = serde_json::to_string(&kind).expect("serialize ReimportConflictKind");
        assert_eq!(encoded, expected_json);
        let decoded: ReimportConflictKind =
            serde_json::from_str(&encoded).expect("deserialize ReimportConflictKind");
        assert_eq!(decoded, kind);
    }

    let choice_cases = [
        (ReimportConflictChoice::KeepOurs, "\"keep_ours\""),
        (ReimportConflictChoice::AcceptTheirs, "\"accept_theirs\""),
        (ReimportConflictChoice::KeepBase, "\"keep_base\""),
    ];
    for (choice, expected_json) in choice_cases {
        let encoded = serde_json::to_string(&choice).expect("serialize ReimportConflictChoice");
        assert_eq!(encoded, expected_json);
        let decoded: ReimportConflictChoice =
            serde_json::from_str(&encoded).expect("deserialize ReimportConflictChoice");
        assert_eq!(decoded, choice);
    }

    let full_item = ReimportConflictItem {
        conflict_id: "c:001".to_owned(),
        kind: ReimportConflictKind::FieldBothModified,
        entity_key: Some("ifc:guid:1234".to_owned()),
        prim_path: "/ModelRoot/Walls/Wall_01".to_owned(),
        layer_path: "models/building/model.usda".to_owned(),
        field_name: Some("fireRating".to_owned()),
        summary: "Both local and source modified fireRating".to_owned(),
        base_summary: Some("60min".to_owned()),
        ours_summary: Some("90min".to_owned()),
        theirs_summary: Some("120min".to_owned()),
        allowed_choices: vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
            ReimportConflictChoice::KeepBase,
        ],
    };
    let encoded_full = serde_json::to_string(&full_item).expect("serialize ReimportConflictItem");
    let decoded_full: ReimportConflictItem =
        serde_json::from_str(&encoded_full).expect("deserialize ReimportConflictItem");
    assert_eq!(decoded_full, full_item);

    let minimal_json = serde_json::json!({
        "conflict_id": "c:002",
        "kind": "uncertain_geometry",
        "prim_path": "/ModelRoot/Mesh_01",
        "layer_path": "models/building/model.usda",
        "summary": "Geometry equivalence could not be proven",
        "allowed_choices": ["keep_ours", "accept_theirs"]
    });
    let decoded_min: ReimportConflictItem =
        serde_json::from_value(minimal_json).expect("deserialize minimal ReimportConflictItem");
    assert_eq!(decoded_min.entity_key, None);
    assert_eq!(decoded_min.field_name, None);
    assert_eq!(decoded_min.base_summary, None);
    assert_eq!(decoded_min.ours_summary, None);
    assert_eq!(decoded_min.theirs_summary, None);

    let reserialized =
        serde_json::to_value(&decoded_min).expect("reserialize minimal ReimportConflictItem");
    let obj = reserialized.as_object().expect("JSON object");
    for omitted in [
        "entity_key",
        "field_name",
        "base_summary",
        "ours_summary",
        "theirs_summary",
    ] {
        assert!(!obj.contains_key(omitted), "{omitted} must be omitted");
    }
}

#[test]
fn reimport_plan_and_confirm_dtos_round_trip_and_default_compat() {
    assert_eq!(PROJECT_REIMPORT_PROTOCOL_VERSION, 1);

    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let token = LocalSelectionToken::new("sel:reimport:01");

    let plan_request = ReimportPlanRequest {
        protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
        project_id,
        model_id,
        source: token.clone(),
        operation_id: "op-reimport-1".to_owned(),
        generation: 4,
    };
    let encoded_req = serde_json::to_string(&plan_request).expect("serialize ReimportPlanRequest");
    let decoded_req: ReimportPlanRequest =
        serde_json::from_str(&encoded_req).expect("deserialize ReimportPlanRequest");
    assert_eq!(decoded_req, plan_request);

    let binding = ReimportApprovalBinding {
        project_id,
        model_id,
        branch: Some("main".to_owned()),
        head_commit_id: Some("1111111111111111111111111111111111111111".to_owned()),
        index_fingerprint: "idx:abc".to_owned(),
        base_snapshot_id: Some("2222222222222222222222222222222222222222".to_owned()),
        ours_fingerprint: "ours:123".to_owned(),
        ours_live_revisions: BTreeMap::from([("models/m/model.usda".to_owned(), 7)]),
        theirs_fingerprint: "theirs:456".to_owned(),
        profile_hash: Some("0123456789abcdef".repeat(4)),
        manifest_fingerprint: "manifest:789".to_owned(),
    };

    let minimal_binding_json = serde_json::json!({
        "project_id": project_id,
        "model_id": model_id,
        "index_fingerprint": "idx:min",
        "ours_fingerprint": "ours:min",
        "theirs_fingerprint": "theirs:min",
        "manifest_fingerprint": "manifest:min"
    });
    let decoded_min_binding: ReimportApprovalBinding = serde_json::from_value(minimal_binding_json)
        .expect("deserialize minimal ReimportApprovalBinding");
    assert_eq!(decoded_min_binding.branch, None);
    assert_eq!(decoded_min_binding.head_commit_id, None);
    assert_eq!(decoded_min_binding.base_snapshot_id, None);
    assert!(decoded_min_binding.ours_live_revisions.is_empty());
    assert_eq!(decoded_min_binding.profile_hash, None);

    let conflict_item = ReimportConflictItem {
        conflict_id: "c:100".to_owned(),
        kind: ReimportConflictKind::DeleteModifyLocalDeleted,
        entity_key: None,
        prim_path: "/ModelRoot/Door_01".to_owned(),
        layer_path: "models/m/model.usda".to_owned(),
        field_name: None,
        summary: "Locally deleted prim modified in incoming source".to_owned(),
        base_summary: None,
        ours_summary: None,
        theirs_summary: None,
        allowed_choices: vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
        ],
    };

    let statuses = [
        (
            ReimportPlanStatus::Ready {
                auto_accepted_theirs_count: 5,
                preserved_ours_count: 2,
                already_consistent_count: 1,
                accepted_retessellation_count: 3,
            },
            "\"kind\":\"ready\"",
        ),
        (
            ReimportPlanStatus::Conflicts {
                conflicts: vec![conflict_item],
                auto_accepted_theirs_count: 4,
                preserved_ours_count: 1,
                already_consistent_count: 0,
                accepted_retessellation_count: 2,
            },
            "\"kind\":\"conflicts\"",
        ),
        (
            ReimportPlanStatus::MissingBase {
                reason: "Legacy v2 model has no source snapshot baseline".to_owned(),
                rebaseline_supported: true,
            },
            "\"kind\":\"missing_base\"",
        ),
        (
            ReimportPlanStatus::Blocked {
                code: ProjectWriteErrorCode::SourceDocumentMismatch,
                reason: "Incoming file does not match source document scope".to_owned(),
            },
            "\"kind\":\"blocked\"",
        ),
    ];

    for (status, expected_tag) in statuses {
        let plan = ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id,
            model_id,
            model_name: "Tower A".to_owned(),
            status,
            binding: binding.clone(),
            comparison_ours: Some(sample_comparison_result("base-rev", "ours-rev")),
            comparison_theirs: Some(sample_comparison_result("base-rev", "theirs-rev")),
            diagnostics: vec!["Retessellated 3 walls within tolerance".to_owned()],
        };
        let encoded = serde_json::to_string(&plan).expect("serialize ReimportPlan");
        assert!(encoded.contains(expected_tag));
        let decoded: ReimportPlan =
            serde_json::from_str(&encoded).expect("deserialize ReimportPlan");
        assert_eq!(decoded, plan);
    }

    let minimal_plan_json = serde_json::json!({
        "protocol_version": PROJECT_REIMPORT_PROTOCOL_VERSION,
        "project_id": project_id,
        "model_id": model_id,
        "model_name": "Tower A",
        "status": {
            "kind": "ready",
            "auto_accepted_theirs_count": 1,
            "preserved_ours_count": 0,
            "already_consistent_count": 0,
            "accepted_retessellation_count": 0
        },
        "binding": decoded_min_binding
    });
    let decoded_min_plan: ReimportPlan =
        serde_json::from_value(minimal_plan_json).expect("deserialize minimal ReimportPlan");
    assert_eq!(decoded_min_plan.comparison_ours, None);
    assert_eq!(decoded_min_plan.comparison_theirs, None);
    assert!(decoded_min_plan.diagnostics.is_empty());

    let confirm_request = ReimportConfirmRequest {
        protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
        project_id,
        model_id,
        source: token,
        binding: binding.clone(),
        resolutions: vec![ReimportConflictResolution {
            conflict_id: "c:100".to_owned(),
            choice: ReimportConflictChoice::KeepOurs,
        }],
        allow_initial_rebaseline: false,
    };
    let encoded_confirm =
        serde_json::to_string(&confirm_request).expect("serialize ReimportConfirmRequest");
    let decoded_confirm: ReimportConfirmRequest =
        serde_json::from_str(&encoded_confirm).expect("deserialize ReimportConfirmRequest");
    assert_eq!(decoded_confirm, confirm_request);

    let minimal_confirm_json = serde_json::json!({
        "protocol_version": PROJECT_REIMPORT_PROTOCOL_VERSION,
        "project_id": project_id,
        "model_id": model_id,
        "source": "sel:reimport:01",
        "binding": binding
    });
    let decoded_min_confirm: ReimportConfirmRequest = serde_json::from_value(minimal_confirm_json)
        .expect("deserialize minimal ReimportConfirmRequest");
    assert!(decoded_min_confirm.resolutions.is_empty());
    assert!(!decoded_min_confirm.allow_initial_rebaseline);

    let repo = sample_repository_summary("main", "3333333333333333333333333333333333333333");
    let project = sample_project_summary(project_id, repo);
    let outcomes = [
        (
            ReimportConfirmOutcome::Completed {
                project,
                model_id,
                new_baseline_snapshot_id: "4444444444444444444444444444444444444444".to_owned(),
                new_baseline_ref: format!(
                    "refs/nemeton/sources/{model_id}/4444444444444444444444444444444444444444"
                ),
                applied_resolutions: 1,
                changed_paths: vec!["project.json".to_owned(), "models/m/model.usda".to_owned()],
            },
            "\"kind\":\"completed\"",
        ),
        (
            ReimportConfirmOutcome::NeedsReplan {
                code: ProjectWriteErrorCode::ReimportStalePlan,
                reason: "Working tree changed since plan computation".to_owned(),
            },
            "\"kind\":\"needs_replan\"",
        ),
        (
            ReimportConfirmOutcome::Blocked {
                code: ProjectWriteErrorCode::ReimportConflict,
                reason: "Unresolved conflict c:100".to_owned(),
            },
            "\"kind\":\"blocked\"",
        ),
    ];

    for (outcome, expected_tag) in outcomes {
        let encoded = serde_json::to_string(&outcome).expect("serialize ReimportConfirmOutcome");
        assert!(encoded.contains(expected_tag));
        let decoded: ReimportConfirmOutcome =
            serde_json::from_str(&encoded).expect("deserialize ReimportConfirmOutcome");
        assert_eq!(decoded, outcome);
    }
}

#[test]
fn branch_merge_enums_preview_confirm_and_outcomes_round_trip_and_default_compat() {
    assert_eq!(PROJECT_BRANCH_MERGE_PROTOCOL_VERSION, 1);

    let kind_cases = [
        (
            BranchMergeConflictKind::ContentConflict,
            "\"content_conflict\"",
        ),
        (
            BranchMergeConflictKind::DeleteModifyConflict,
            "\"delete_modify_conflict\"",
        ),
        (
            BranchMergeConflictKind::AddAddConflict,
            "\"add_add_conflict\"",
        ),
        (
            BranchMergeConflictKind::ModeOrTypeConflict,
            "\"mode_or_type_conflict\"",
        ),
        (
            BranchMergeConflictKind::ManifestConflict,
            "\"manifest_conflict\"",
        ),
        (
            BranchMergeConflictKind::UsdCompositionInvalid,
            "\"usd_composition_invalid\"",
        ),
    ];
    for (kind, expected_json) in kind_cases {
        let encoded = serde_json::to_string(&kind).expect("serialize BranchMergeConflictKind");
        assert_eq!(encoded, expected_json);
        let decoded: BranchMergeConflictKind =
            serde_json::from_str(&encoded).expect("deserialize BranchMergeConflictKind");
        assert_eq!(decoded, kind);
    }

    let choice_cases = [
        (BranchMergeConflictChoice::KeepOurs, "\"keep_ours\""),
        (BranchMergeConflictChoice::AcceptTheirs, "\"accept_theirs\""),
    ];
    for (choice, expected_json) in choice_cases {
        let encoded = serde_json::to_string(&choice).expect("serialize BranchMergeConflictChoice");
        assert_eq!(encoded, expected_json);
        let decoded: BranchMergeConflictChoice =
            serde_json::from_str(&encoded).expect("deserialize BranchMergeConflictChoice");
        assert_eq!(decoded, choice);
    }

    let project_id = ProjectId::new_v4();
    let preview_req = BranchMergePreviewRequest {
        protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
        project_id,
        source_branch: "feature/structural".to_owned(),
    };
    let encoded_req =
        serde_json::to_string(&preview_req).expect("serialize BranchMergePreviewRequest");
    let decoded_req: BranchMergePreviewRequest =
        serde_json::from_str(&encoded_req).expect("deserialize BranchMergePreviewRequest");
    assert_eq!(decoded_req, preview_req);

    let conflict_item = BranchMergeConflictItem {
        conflict_id: "mc:01".to_owned(),
        path: "scenes/Main.usda".to_owned(),
        kind: BranchMergeConflictKind::ContentConflict,
        summary: "Both branches modified /SceneRoot/Grid".to_owned(),
        ours_preview: Some("float spacing = 6.0".to_owned()),
        theirs_preview: Some("float spacing = 7.5".to_owned()),
        allowed_choices: vec![
            BranchMergeConflictChoice::KeepOurs,
            BranchMergeConflictChoice::AcceptTheirs,
        ],
    };

    let minimal_conflict_json = serde_json::json!({
        "conflict_id": "mc:02",
        "path": "project.json",
        "kind": "manifest_conflict",
        "summary": "Conflicting display names",
        "allowed_choices": ["keep_ours", "accept_theirs"]
    });
    let decoded_min_conflict: BranchMergeConflictItem =
        serde_json::from_value(minimal_conflict_json)
            .expect("deserialize minimal BranchMergeConflictItem");
    assert_eq!(decoded_min_conflict.ours_preview, None);
    assert_eq!(decoded_min_conflict.theirs_preview, None);
    let reserialized_min_conflict =
        serde_json::to_value(&decoded_min_conflict).expect("reserialize conflict");
    let conflict_obj = reserialized_min_conflict.as_object().expect("JSON object");
    assert!(!conflict_obj.contains_key("ours_preview"));
    assert!(!conflict_obj.contains_key("theirs_preview"));

    let binding = BranchMergeBinding {
        project_id,
        target_branch: "main".to_owned(),
        source_branch: "feature/structural".to_owned(),
        target_head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        source_head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        merge_base: Some("cccccccccccccccccccccccccccccccccccccccc".to_owned()),
        index_fingerprint: "idx:clean".to_owned(),
    };

    let minimal_binding_json = serde_json::json!({
        "project_id": project_id,
        "target_branch": "main",
        "source_branch": "orphan",
        "target_head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "source_head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "index_fingerprint": "idx:clean"
    });
    let decoded_min_binding: BranchMergeBinding = serde_json::from_value(minimal_binding_json)
        .expect("deserialize minimal BranchMergeBinding");
    assert_eq!(decoded_min_binding.merge_base, None);

    let statuses = [
        (
            BranchMergePreviewStatus::UpToDate,
            "\"kind\":\"up_to_date\"",
        ),
        (
            BranchMergePreviewStatus::FastForward,
            "\"kind\":\"fast_forward\"",
        ),
        (
            BranchMergePreviewStatus::CleanMerge,
            "\"kind\":\"clean_merge\"",
        ),
        (
            BranchMergePreviewStatus::Conflicts {
                conflicts: vec![conflict_item.clone()],
            },
            "\"kind\":\"conflicts\"",
        ),
        (
            BranchMergePreviewStatus::Blocked {
                code: ProjectWriteErrorCode::MergeUnrelatedHistories,
                reason: "Branches do not share a common ancestor".to_owned(),
            },
            "\"kind\":\"blocked\"",
        ),
    ];

    for (status, expected_tag) in statuses {
        let preview = BranchMergePreview {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            target_branch: "main".to_owned(),
            source_branch: "feature/structural".to_owned(),
            status,
            binding: binding.clone(),
            changed_paths: vec!["scenes/Main.usda".to_owned()],
            validation_notes: vec!["Manifest v3 validated".to_owned()],
        };
        let encoded = serde_json::to_string(&preview).expect("serialize BranchMergePreview");
        assert!(encoded.contains(expected_tag));
        let decoded: BranchMergePreview =
            serde_json::from_str(&encoded).expect("deserialize BranchMergePreview");
        assert_eq!(decoded, preview);
    }

    let minimal_preview_json = serde_json::json!({
        "protocol_version": PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
        "project_id": project_id,
        "target_branch": "main",
        "source_branch": "feature/structural",
        "status": { "kind": "clean_merge" },
        "binding": binding.clone()
    });
    let decoded_min_preview: BranchMergePreview = serde_json::from_value(minimal_preview_json)
        .expect("deserialize minimal BranchMergePreview");
    assert!(decoded_min_preview.changed_paths.is_empty());
    assert!(decoded_min_preview.validation_notes.is_empty());

    let confirm_req = BranchMergeConfirmRequest {
        protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
        project_id,
        source_branch: "feature/structural".to_owned(),
        binding: binding.clone(),
        resolutions: vec![BranchMergeConflictResolution {
            conflict_id: "mc:01".to_owned(),
            choice: BranchMergeConflictChoice::AcceptTheirs,
        }],
        message: Some("Merge feature/structural into main".to_owned()),
    };
    let encoded_confirm =
        serde_json::to_string(&confirm_req).expect("serialize BranchMergeConfirmRequest");
    let decoded_confirm: BranchMergeConfirmRequest =
        serde_json::from_str(&encoded_confirm).expect("deserialize BranchMergeConfirmRequest");
    assert_eq!(decoded_confirm, confirm_req);

    let minimal_confirm_json = serde_json::json!({
        "protocol_version": PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
        "project_id": project_id,
        "source_branch": "feature/structural",
        "binding": binding
    });
    let decoded_min_confirm: BranchMergeConfirmRequest =
        serde_json::from_value(minimal_confirm_json)
            .expect("deserialize minimal BranchMergeConfirmRequest");
    assert!(decoded_min_confirm.resolutions.is_empty());
    assert_eq!(decoded_min_confirm.message, None);

    let revision = RevisionSummary {
        id: "dddddddddddddddddddddddddddddddddddddddd".to_owned(),
    };
    let repository = sample_repository_summary("main", &revision.id);
    let project = sample_project_summary(project_id, repository.clone());
    let model_id = ModelId::new_v4();
    let nodes = vec![ProjectContentNode::Model {
        model_id,
        name: "Tower A".to_owned(),
        source: ModelSourceSummary {
            kind: ModelSourceKind::Usd,
            source_baseline_id: Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned()),
        },
    }];
    let counts = ProjectContentCounts {
        scenes: 1,
        models: 1,
        scene_placements: 0,
        model_placements: 1,
    };

    let outcomes = [
        (
            BranchMergeOutcome::Merged {
                project,
                repository: repository.clone(),
                nodes,
                counts,
                revision,
                fast_forward: false,
                changed_paths: vec!["scenes/Main.usda".to_owned()],
            },
            "\"kind\":\"merged\"",
        ),
        (
            BranchMergeOutcome::UpToDate { repository },
            "\"kind\":\"up_to_date\"",
        ),
        (
            BranchMergeOutcome::Blocked {
                code: ProjectWriteErrorCode::MergeConflict,
                reason: "Unresolved conflict on scenes/Main.usda".to_owned(),
                conflicts: vec![conflict_item],
            },
            "\"kind\":\"blocked\"",
        ),
    ];

    for (outcome, expected_tag) in outcomes {
        let encoded = serde_json::to_string(&outcome).expect("serialize BranchMergeOutcome");
        assert!(encoded.contains(expected_tag));
        let decoded: BranchMergeOutcome =
            serde_json::from_str(&encoded).expect("deserialize BranchMergeOutcome");
        assert_eq!(decoded, outcome);
    }

    let minimal_blocked_json = serde_json::json!({
        "kind": "blocked",
        "code": "merge_validation_failed",
        "reason": "Merged USD composition failed validation"
    });
    let decoded_min_blocked: BranchMergeOutcome = serde_json::from_value(minimal_blocked_json)
        .expect("deserialize minimal blocked BranchMergeOutcome");
    assert_eq!(
        decoded_min_blocked,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeValidationFailed,
            reason: "Merged USD composition failed validation".to_owned(),
            conflicts: Vec::new(),
        }
    );
}
