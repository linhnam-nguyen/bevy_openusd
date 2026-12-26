use std::collections::BTreeMap;

use project_protocol::{
    AdoptionBoundaryProposal, AdoptionConflictItem, AdoptionConflictKind, AdoptionDiagnostic,
    AdoptionDiagnosticSeverity, AdoptionMatchedPrim, AdoptionPatternSelector,
    AdoptionPrimWriteStatus, AdoptionPropertyDescriptor, AdoptionPropertySource,
    AdoptionProposalConfidence, AdoptionSubtreeSummary, AdoptionTargetRole,
    GenericAdoptionApplyOutcome, GenericAdoptionApplyRequest, GenericAdoptionInspectRequest,
    GenericAdoptionInspection, GenericAdoptionPreview, GenericAdoptionPreviewBinding,
    GenericAdoptionPreviewRequest, GenericAdoptionPreviewStatus, GenericAdoptionSourceGeneration,
    PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION, ProjectWriteErrorCode,
};
use usd_project::{
    BranchSummary, CommitSummary, ModelId, ProjectCapabilities, ProjectContentCounts, ProjectId,
    ProjectIssueSummary, ProjectPeopleSummary, ProjectRoot, ProjectSummary, RepositorySummary,
    RevisionSummary, SceneId,
};

fn sample_project_summary(project_id: ProjectId) -> ProjectSummary {
    let revision = RevisionSummary {
        id: "abcdef0123456789abcdef0123456789abcdef01".to_owned(),
    };
    let repository = RepositorySummary {
        active_branch: Some("main".to_owned()),
        branches: vec![BranchSummary {
            name: "main".to_owned(),
            tip: revision.clone(),
            is_current: true,
        }],
        dirty: false,
        head: Some(revision.clone()),
        latest_commit: Some(CommitSummary {
            revision,
            subject: "Baseline commit".to_owned(),
            author: "Jordan Lee".to_owned(),
            authored_at_seconds: 1_775_040_000,
        }),
    };
    ProjectSummary {
        id: project_id,
        name: "Plant Facility".to_owned(),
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

fn sample_source_generation() -> GenericAdoptionSourceGeneration {
    let mut live_revisions = BTreeMap::new();
    live_revisions.insert("models/plant/plant.usda".to_owned(), 4);
    GenericAdoptionSourceGeneration {
        branch: Some("main".to_owned()),
        head_commit_id: Some("1111111111111111111111111111111111111111".to_owned()),
        index_fingerprint: "idx-fp-01".to_owned(),
        manifest_fingerprint: "manifest-fp-01".to_owned(),
        closure_fingerprint: "closure-fp-01".to_owned(),
        live_revisions,
    }
}

#[test]
fn generic_adoption_error_codes_and_enum_tags_are_stable() {
    assert_eq!(PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION, 1);

    let codes = [
        (
            ProjectWriteErrorCode::ReadOnlyPermissionDenied,
            "\"read_only_permission_denied\"",
        ),
        (
            ProjectWriteErrorCode::AdoptionConflict,
            "\"adoption_conflict\"",
        ),
        (
            ProjectWriteErrorCode::AdoptionSelectorInvalid,
            "\"adoption_selector_invalid\"",
        ),
    ];
    for (code, expected_json) in codes {
        let encoded = serde_json::to_string(&code).expect("serialize error code");
        assert_eq!(encoded, expected_json, "stable snake_case wire tag");
        let decoded: ProjectWriteErrorCode =
            serde_json::from_str(&encoded).expect("deserialize error code");
        assert_eq!(decoded, code);
    }

    let attr_source = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };
    let attr_json = serde_json::to_value(&attr_source).expect("serialize attribute source");
    assert_eq!(attr_json["kind"], "attribute");
    assert_eq!(attr_json["name"], "equipmentTag");
    assert_eq!(
        serde_json::from_value::<AdoptionPropertySource>(attr_json)
            .expect("deserialize attribute source"),
        attr_source
    );

    let prim_name_source = AdoptionPropertySource::PrimName;
    let prim_name_json = serde_json::to_value(&prim_name_source).expect("serialize prim_name");
    assert_eq!(prim_name_json["kind"], "prim_name");
    assert_eq!(
        serde_json::from_value::<AdoptionPropertySource>(prim_name_json)
            .expect("deserialize prim_name"),
        prim_name_source
    );

    for (role, tag) in [
        (AdoptionTargetRole::Instance, "\"instance\""),
        (AdoptionTargetRole::Type, "\"type\""),
    ] {
        let encoded = serde_json::to_string(&role).expect("serialize role");
        assert_eq!(encoded, tag);
        assert_eq!(
            serde_json::from_str::<AdoptionTargetRole>(&encoded).expect("deserialize role"),
            role
        );
    }

    for (confidence, tag) in [
        (AdoptionProposalConfidence::High, "\"high\""),
        (AdoptionProposalConfidence::Medium, "\"medium\""),
        (AdoptionProposalConfidence::Uncertain, "\"uncertain\""),
    ] {
        let encoded = serde_json::to_string(&confidence).expect("serialize confidence");
        assert_eq!(encoded, tag);
        assert_eq!(
            serde_json::from_str::<AdoptionProposalConfidence>(&encoded)
                .expect("deserialize confidence"),
            confidence
        );
    }

    for (status, tag) in [
        (AdoptionPrimWriteStatus::WillEnrich, "\"will_enrich\""),
        (
            AdoptionPrimWriteStatus::AlreadyAdopted,
            "\"already_adopted\"",
        ),
        (AdoptionPrimWriteStatus::Blocked, "\"blocked\""),
    ] {
        let encoded = serde_json::to_string(&status).expect("serialize prim status");
        assert_eq!(encoded, tag);
        assert_eq!(
            serde_json::from_str::<AdoptionPrimWriteStatus>(&encoded)
                .expect("deserialize prim status"),
            status
        );
    }

    let conflict_kinds = [
        (
            AdoptionConflictKind::InvalidSelector,
            "\"invalid_selector\"",
        ),
        (
            AdoptionConflictKind::MissingIdentityProperty,
            "\"missing_identity_property\"",
        ),
        (
            AdoptionConflictKind::InvalidIdentityValueType,
            "\"invalid_identity_value_type\"",
        ),
        (
            AdoptionConflictKind::EmptyOrInvalidIdentityValue,
            "\"empty_or_invalid_identity_value\"",
        ),
        (
            AdoptionConflictKind::DuplicateIdentity,
            "\"duplicate_identity\"",
        ),
        (
            AdoptionConflictKind::NamespaceConflict,
            "\"namespace_conflict\"",
        ),
        (
            AdoptionConflictKind::ReadOnlyOrNonOwnedLayer,
            "\"read_only_or_non_owned_layer\"",
        ),
        (
            AdoptionConflictKind::PrototypeOrProxyPrim,
            "\"prototype_or_proxy_prim\"",
        ),
        (
            AdoptionConflictKind::NonDefPrimSpec,
            "\"non_def_prim_spec\"",
        ),
        (
            AdoptionConflictKind::PermissionDenied,
            "\"permission_denied\"",
        ),
        (
            AdoptionConflictKind::UnsavedLiveEdits,
            "\"unsaved_live_edits\"",
        ),
        (
            AdoptionConflictKind::ConflictedIndex,
            "\"conflicted_index\"",
        ),
        (
            AdoptionConflictKind::NoMatchingPrims,
            "\"no_matching_prims\"",
        ),
    ];
    for (kind, tag) in conflict_kinds {
        let encoded = serde_json::to_string(&kind).expect("serialize conflict kind");
        assert_eq!(encoded, tag);
        assert_eq!(
            serde_json::from_str::<AdoptionConflictKind>(&encoded)
                .expect("deserialize conflict kind"),
            kind
        );
    }
}

#[test]
fn generic_adoption_inspect_dtos_round_trip() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();

    let request = GenericAdoptionInspectRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
    };
    let encoded_req = serde_json::to_string(&request).expect("serialize inspect request");
    let decoded_req: GenericAdoptionInspectRequest =
        serde_json::from_str(&encoded_req).expect("deserialize inspect request");
    assert_eq!(decoded_req, request);

    let selector_without_filter = AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: None,
    };
    let selector_json =
        serde_json::to_value(&selector_without_filter).expect("serialize selector without filter");
    assert!(
        selector_json.get("prim_type_filter").is_none(),
        "prim_type_filter should be omitted when None"
    );
    let decoded_selector: AdoptionPatternSelector =
        serde_json::from_value(selector_json).expect("deserialize selector without filter");
    assert_eq!(decoded_selector, selector_without_filter);

    let inspection = GenericAdoptionInspection {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
        model_name: "Plant".to_owned(),
        source_generation: sample_source_generation(),
        writable_permission: true,
        read_only_reason: None,
        total_inspected_prims: 18,
        writable_prim_count: 15,
        already_adopted_prim_count: 2,
        read_only_or_proxy_prim_count: 3,
        subtrees: vec![AdoptionSubtreeSummary {
            prim_path: "/World/Pumps".to_owned(),
            type_name: Some("Xform".to_owned()),
            writable_descendant_count: 6,
            already_adopted_count: 0,
            read_only_descendant_count: 0,
        }],
        proposals: vec![AdoptionBoundaryProposal {
            proposal_id: "proposal-pumps".to_owned(),
            label: "/World/Pumps/* (Xform)".to_owned(),
            suggested_selector: AdoptionPatternSelector {
                subtree_root: "/World/Pumps".to_owned(),
                prim_pattern: "/World/Pumps/*".to_owned(),
                prim_type_filter: Some("Xform".to_owned()),
            },
            matched_prim_count: 3,
            sample_prim_paths: vec![
                "/World/Pumps/Pump_01".to_owned(),
                "/World/Pumps/Pump_02".to_owned(),
                "/World/Pumps/Pump_03".to_owned(),
            ],
            structural_summary: "3 Xform prims with recurring child meshes".to_owned(),
            evidence: vec!["3 siblings share identical child structure".to_owned()],
            uncertainty_notes: vec![],
            confidence: AdoptionProposalConfidence::High,
            recommended_id_properties: vec![AdoptionPropertySource::Attribute {
                name: "equipmentTag".to_owned(),
            }],
        }],
        available_properties: vec![
            AdoptionPropertyDescriptor {
                source: AdoptionPropertySource::Attribute {
                    name: "equipmentTag".to_owned(),
                },
                label: "equipmentTag".to_owned(),
                usd_type_names: vec!["string".to_owned()],
                present_count: 3,
                non_empty_count: 3,
                unique_in_current_file: true,
                eligible_for_identity: true,
                eligible_for_display_name: true,
                ineligibility_reason: None,
                stability_caution: None,
            },
            AdoptionPropertyDescriptor {
                source: AdoptionPropertySource::PrimName,
                label: "Prim Name".to_owned(),
                usd_type_names: vec!["prim_name".to_owned()],
                present_count: 15,
                non_empty_count: 15,
                unique_in_current_file: true,
                eligible_for_identity: true,
                eligible_for_display_name: true,
                ineligibility_reason: None,
                stability_caution: Some(
                    "Prim names may change on rename, reparent, or re-export.".to_owned(),
                ),
            },
        ],
        diagnostics: vec![AdoptionDiagnostic {
            code: "referenced_subtree_read_only".to_owned(),
            severity: AdoptionDiagnosticSeverity::Info,
            layer: Some("models/plant/plant.usda".to_owned()),
            prim_path: Some("/World/ExternalRef".to_owned()),
            message: "Referenced subtree is read-only and excluded from writes.".to_owned(),
        }],
    };

    let encoded = serde_json::to_string(&inspection).expect("serialize inspection");
    let decoded: GenericAdoptionInspection =
        serde_json::from_str(&encoded).expect("deserialize inspection");
    assert_eq!(decoded, inspection);
}

#[test]
fn generic_adoption_preview_and_apply_dtos_round_trip() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let selector = AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: Some("Xform".to_owned()),
    };

    let preview_req = GenericAdoptionPreviewRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
        selectors: vec![selector.clone()],
        identity_property: AdoptionPropertySource::Attribute {
            name: "equipmentTag".to_owned(),
        },
        display_name_property: Some(AdoptionPropertySource::Attribute {
            name: "displayName".to_owned(),
        }),
        role: AdoptionTargetRole::Instance,
        type_id_property: None,
    };
    let preview_req_json = serde_json::to_value(&preview_req).expect("serialize preview request");
    assert!(
        preview_req_json.get("type_id_property").is_none(),
        "type_id_property should be omitted when None"
    );
    assert_eq!(
        serde_json::from_value::<GenericAdoptionPreviewRequest>(preview_req_json)
            .expect("deserialize preview request"),
        preview_req
    );

    let binding = GenericAdoptionPreviewBinding {
        project_id,
        model_id,
        source_generation: sample_source_generation(),
        matched_prim_set_hash: "matched-hash-01".to_owned(),
        preview_hash: "preview-hash-01".to_owned(),
    };

    let ready_preview = GenericAdoptionPreview {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
        model_name: "Plant".to_owned(),
        status: GenericAdoptionPreviewStatus::Ready {
            to_enrich_count: 2,
            already_adopted_count: 1,
            untouched_generic_count: 9,
        },
        binding: binding.clone(),
        selectors: vec![selector.clone()],
        identity_property: AdoptionPropertySource::Attribute {
            name: "equipmentTag".to_owned(),
        },
        display_name_property: Some(AdoptionPropertySource::PrimName),
        role: AdoptionTargetRole::Instance,
        type_id_property: Some(AdoptionPropertySource::Attribute {
            name: "pumpClass".to_owned(),
        }),
        matched_prims: vec![AdoptionMatchedPrim {
            layer: Some("models/plant/plant.usda".to_owned()),
            prim_path: "/World/Pumps/Pump_01".to_owned(),
            type_name: Some("Xform".to_owned()),
            native_id: Some("P-101".to_owned()),
            scoped_entity_key: Some("eng:model-01:generic_adoption:instance:P-101".to_owned()),
            display_name: Some("Pump_01".to_owned()),
            type_id: Some("CENTRIFUGAL".to_owned()),
            status: AdoptionPrimWriteStatus::WillEnrich,
            status_detail: None,
        }],
        conflicts: Vec::new(),
        stability_warnings: vec![
            "Uniqueness in the current USD file does not prove stability across future exports."
                .to_owned(),
        ],
        diagnostics: Vec::new(),
        capability_note:
            "Selective adoption enriches matched existing prims without restructuring hierarchy."
                .to_owned(),
    };
    let preview_json = serde_json::to_value(&ready_preview).expect("serialize ready preview");
    assert_eq!(preview_json["status"]["kind"], "ready");
    assert_eq!(
        serde_json::from_value::<GenericAdoptionPreview>(preview_json)
            .expect("deserialize ready preview"),
        ready_preview
    );

    let blocked_status = GenericAdoptionPreviewStatus::Blocked {
        code: ProjectWriteErrorCode::AdoptionConflict,
        reason: "Duplicate identity detected".to_owned(),
    };
    let blocked_status_json =
        serde_json::to_value(&blocked_status).expect("serialize blocked preview status");
    assert_eq!(blocked_status_json["kind"], "blocked");
    assert_eq!(
        serde_json::from_value::<GenericAdoptionPreviewStatus>(blocked_status_json)
            .expect("deserialize blocked preview status"),
        blocked_status
    );

    let apply_req = GenericAdoptionApplyRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
        binding,
        selectors: vec![selector],
        identity_property: AdoptionPropertySource::PrimName,
        display_name_property: None,
        role: AdoptionTargetRole::Type,
        type_id_property: None,
        user_acknowledged_stability_warning: true,
    };
    let apply_req_json = serde_json::to_value(&apply_req).expect("serialize apply request");
    assert!(apply_req_json.get("type_id_property").is_none());
    assert_eq!(
        serde_json::from_value::<GenericAdoptionApplyRequest>(apply_req_json)
            .expect("deserialize apply request"),
        apply_req
    );

    let completed = GenericAdoptionApplyOutcome::Completed {
        project: Box::new(sample_project_summary(project_id)),
        model_id,
        enriched_count: 2,
        already_adopted_count: 1,
        untouched_generic_count: 9,
        changed_paths: vec!["models/plant/plant.usda".to_owned()],
    };
    let completed_json = serde_json::to_value(&completed).expect("serialize completed outcome");
    assert_eq!(completed_json["kind"], "completed");
    assert_eq!(
        serde_json::from_value::<GenericAdoptionApplyOutcome>(completed_json)
            .expect("deserialize completed outcome"),
        completed
    );

    let stale = GenericAdoptionApplyOutcome::StalePreview {
        code: ProjectWriteErrorCode::StaleApproval,
        reason: "Model files changed since preview".to_owned(),
    };
    let stale_json = serde_json::to_value(&stale).expect("serialize stale outcome");
    assert_eq!(stale_json["kind"], "stale_preview");
    assert_eq!(
        serde_json::from_value::<GenericAdoptionApplyOutcome>(stale_json)
            .expect("deserialize stale outcome"),
        stale
    );

    let blocked = GenericAdoptionApplyOutcome::Blocked {
        code: ProjectWriteErrorCode::AdoptionConflict,
        reason: "Blocking conflicts prevent apply".to_owned(),
        conflicts: vec![AdoptionConflictItem {
            conflict_id: "conflict-01".to_owned(),
            kind: AdoptionConflictKind::DuplicateIdentity,
            layer: Some("models/plant/plant.usda".to_owned()),
            prim_path: Some("/World/Pumps/Pump_02".to_owned()),
            property: Some("equipmentTag".to_owned()),
            summary: "Duplicate identity 'P-101'".to_owned(),
            detail: "Already claimed by /World/Pumps/Pump_01".to_owned(),
        }],
    };
    let blocked_json = serde_json::to_value(&blocked).expect("serialize blocked outcome");
    assert_eq!(blocked_json["kind"], "blocked");
    assert_eq!(
        serde_json::from_value::<GenericAdoptionApplyOutcome>(blocked_json)
            .expect("deserialize blocked outcome"),
        blocked
    );
}
