use project_protocol::{
    PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION, ProfileMigrationApplyOutcome,
    ProfileMigrationApplyRequest, ProfileMigrationBinding, ProfileMigrationEntry,
    ProfileMigrationMappingStatus, ProfileMigrationPreview, ProfileMigrationPreviewRequest,
    ProfileMigrationStatus, ProfileMigrationSummary, ProfileProvenanceBadge, ProjectWriteErrorCode,
};
use usd_model::{EngineeringEntityKey, EngineeringRole, HashDigest, SourceDocumentScope};
use usd_project::{
    BranchSummary, CommitSummary, ModelId, ProjectCapabilities, ProjectContentCounts, ProjectId,
    ProjectIssueSummary, ProjectPeopleSummary, ProjectRoot, ProjectSummary, RepositorySummary,
    RevisionSummary,
};

fn sample_project_summary(project_id: ProjectId, model_id: ModelId) -> ProjectSummary {
    let revision = RevisionSummary {
        id: "1111111111111111111111111111111111111111".to_owned(),
    };
    ProjectSummary {
        id: project_id,
        name: "Engineering Plant".to_owned(),
        root: ProjectRoot::Model(model_id),
        counts: ProjectContentCounts {
            scenes: 0,
            models: 1,
            scene_placements: 0,
            model_placements: 0,
        },
        repository: RepositorySummary {
            active_branch: Some("main".to_owned()),
            branches: vec![BranchSummary {
                name: "main".to_owned(),
                tip: revision.clone(),
                is_current: true,
            }],
            dirty: true,
            head: Some(revision.clone()),
            latest_commit: Some(CommitSummary {
                revision,
                subject: "Initial import".to_owned(),
                author: "Alex Rivera".to_owned(),
                authored_at_seconds: 1_775_040_000,
            }),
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

fn sample_binding(project_id: ProjectId, model_id: ModelId) -> ProfileMigrationBinding {
    ProfileMigrationBinding {
        project_id,
        model_id,
        branch: Some("main".to_owned()),
        head_commit_id: Some("1111111111111111111111111111111111111111".to_owned()),
        ours_fingerprint: "aa".repeat(32),
        manifest_fingerprint: "bb".repeat(32),
        prior_profile_hash: Some("cc".repeat(32)),
        target_profile_id: Some("revit_hoops_cad".to_owned()),
        target_profile_version: Some("2.0.0".to_owned()),
        target_profile_hash: Some("dd".repeat(32)),
        migration_plan_hash: "ee".repeat(32),
    }
}

#[test]
fn profile_migration_write_error_code_serializes_as_snake_case() {
    let encoded = serde_json::to_string(&ProjectWriteErrorCode::ProfileMigrationUnresolved)
        .expect("serialize ProfileMigrationUnresolved");
    assert_eq!(encoded, "\"profile_migration_unresolved\"");
    let decoded: ProjectWriteErrorCode =
        serde_json::from_str(&encoded).expect("deserialize ProfileMigrationUnresolved");
    assert_eq!(decoded, ProjectWriteErrorCode::ProfileMigrationUnresolved);
}

#[test]
fn profile_migration_preview_and_status_variants_round_trip() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let scope = SourceDocumentScope::try_new("model:plant").expect("valid scope");

    let request = ProfileMigrationPreviewRequest {
        protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
        project_id,
        model_id,
    };
    let req_json = serde_json::to_string(&request).expect("serialize preview request");
    let req_decoded: ProfileMigrationPreviewRequest =
        serde_json::from_str(&req_json).expect("deserialize preview request");
    assert_eq!(req_decoded, request);

    let statuses = [
        (ProfileMigrationStatus::UpToDate, "up_to_date"),
        (
            ProfileMigrationStatus::MigrationAvailable,
            "migration_available",
        ),
        (
            ProfileMigrationStatus::GenericOrNoMatchingProfile {
                reason: "generic USD model without exporter profile".to_owned(),
            },
            "generic_or_no_matching_profile",
        ),
        (
            ProfileMigrationStatus::Blocked {
                code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
                reason: "unresolved identity attribute".to_owned(),
            },
            "blocked",
        ),
    ];
    for (status, expected_kind) in statuses {
        let value = serde_json::to_value(&status).expect("serialize status");
        assert_eq!(value["kind"], expected_kind);
        let decoded: ProfileMigrationStatus =
            serde_json::from_value(value).expect("deserialize status");
        assert_eq!(decoded, status);
    }

    let summary = ProfileMigrationSummary {
        prior_profile_id: Some("revit_hoops_cad".to_owned()),
        prior_profile_version: Some("1.0.0".to_owned()),
        prior_profile_hash: Some(HashDigest::new([0x11; 32])),
        active_profile_id: Some("revit_hoops_cad".to_owned()),
        active_profile_version: Some("2.0.0".to_owned()),
        active_profile_hash: Some(HashDigest::new([0x22; 32])),
        preserved_count: 2,
        reconciled_count: 1,
        boundary_added_count: 1,
        boundary_removed_count: 1,
        unresolved_count: 0,
        entries: vec![ProfileMigrationEntry {
            layer_id: "models/plant/model.usda".to_owned(),
            prim_path: "/World/Pump_01".to_owned(),
            status: ProfileMigrationMappingStatus::Reconciled,
            prior_key: Some(
                EngineeringEntityKey::try_new(
                    scope.clone(),
                    "revit",
                    EngineeringRole::Instance,
                    "OLD-01",
                )
                .expect("valid prior key"),
            ),
            current_key: Some(
                EngineeringEntityKey::try_new(scope, "revit", EngineeringRole::Instance, "NEW-01")
                    .expect("valid current key"),
            ),
            prior_type_key: None,
            current_type_key: None,
            reason: "reconciled to upgraded profile attribute".to_owned(),
        }],
        diagnostics: Vec::new(),
    };

    let preview = ProfileMigrationPreview {
        protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
        project_id,
        model_id,
        model_name: "Plant Model".to_owned(),
        status: ProfileMigrationStatus::MigrationAvailable,
        prior_profile: Some(ProfileProvenanceBadge {
            profile_id: "revit_hoops_cad".to_owned(),
            profile_version: "1.0.0".to_owned(),
            profile_hash: "11".repeat(32),
            source_system: "revit".to_owned(),
        }),
        target_profile: Some(ProfileProvenanceBadge {
            profile_id: "revit_hoops_cad".to_owned(),
            profile_version: "2.0.0".to_owned(),
            profile_hash: "22".repeat(32),
            source_system: "revit".to_owned(),
        }),
        summary,
        affected_paths: vec!["models/plant/model.usda".to_owned()],
        untouched_generic_adoption_count: 3,
        requires_canonical_usda_write: true,
        binding: sample_binding(project_id, model_id),
        diagnostics: Vec::new(),
    };

    let preview_json = serde_json::to_string(&preview).expect("serialize preview");
    let preview_decoded: ProfileMigrationPreview =
        serde_json::from_str(&preview_json).expect("deserialize preview");
    assert_eq!(preview_decoded, preview);
}

#[test]
fn profile_migration_apply_request_and_outcomes_round_trip() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let binding = sample_binding(project_id, model_id);

    let apply_request = ProfileMigrationApplyRequest {
        protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
        project_id,
        model_id,
        binding,
        user_confirmed_canonical_write: true,
    };
    let req_json = serde_json::to_string(&apply_request).expect("serialize apply request");
    let req_decoded: ProfileMigrationApplyRequest =
        serde_json::from_str(&req_json).expect("deserialize apply request");
    assert_eq!(req_decoded, apply_request);

    let outcomes = [
        (
            ProfileMigrationApplyOutcome::Completed {
                project: Box::new(sample_project_summary(project_id, model_id)),
                model_id,
                summary: ProfileMigrationSummary::default(),
                changed_paths: vec![
                    "models/plant/model.usda".to_owned(),
                    "project.usdhub.json".to_owned(),
                ],
                prior_profile_hash: Some("11".repeat(32)),
                applied_profile_hash: "22".repeat(32),
            },
            "completed",
        ),
        (
            ProfileMigrationApplyOutcome::StalePreview {
                code: ProjectWriteErrorCode::StaleApproval,
                reason: "working tree changed after preview".to_owned(),
            },
            "stale_preview",
        ),
        (
            ProfileMigrationApplyOutcome::Blocked {
                code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
                reason: "unresolved prims block canonical migration".to_owned(),
                unresolved_count: 2,
                diagnostics: vec!["/World/Pump_02 missing native id".to_owned()],
            },
            "blocked",
        ),
    ];

    for (outcome, expected_kind) in outcomes {
        let value = serde_json::to_value(&outcome).expect("serialize outcome");
        assert_eq!(value["kind"], expected_kind);
        let decoded: ProfileMigrationApplyOutcome =
            serde_json::from_value(value).expect("deserialize outcome");
        assert_eq!(decoded, outcome);
    }
}
