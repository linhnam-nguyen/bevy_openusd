use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use openusd::ar::DefaultResolver;
use openusd::sdf::{ChildrenKey, FieldKey, Layer, Path as SdfPath};
use openusd::usd::{InitialLoadSet, Stage};
use openusd::vt::Value;
use tempfile::TempDir;
use usd_model::{
    EngineeringEntityKey, EngineeringRole, HashDigest, SourceDocumentScope, TypeAttributionStatus,
};
use usd_semantic::{
    AdoptionApplyError, AdoptionConflictKind, AdoptionPropertySource, AdoptionSelectorInput,
    DerivedExtractionInput, NEMETON_CUSTOM_DATA_KEY, PrimWriteStatus, ProposalConfidence,
    SelectiveAdoptionApplyReport, SelectiveAdoptionSpec, SemanticConfig,
    adoption_stability_warnings, extract_derived_index, inspect_generic_adoption_closure,
    prepare_selective_adoption, preview_selective_adoption,
};

fn prepare_and_apply(
    root: &Path,
    layers: &[PathBuf],
    scope: &SourceDocumentScope,
    spec: &SelectiveAdoptionSpec,
    expected_hash: &HashDigest,
) -> Result<SelectiveAdoptionApplyReport, AdoptionApplyError> {
    let prepared = prepare_selective_adoption(root, layers, scope, spec)?;
    prepared.apply_to_directory(root, layers, expected_hash)
}

fn write_usda(dir: &Path, rel: &str, content: &str) -> PathBuf {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write usda fixture");
    path
}

fn test_scope() -> SourceDocumentScope {
    SourceDocumentScope::try_new("model-generic-facility").expect("valid source scope")
}

fn plant_two_subtrees_usda() -> &'static str {
    r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "World"
{
    def Xform "Pumps"
    {
        reorder nameChildren = ["Pump_02", "Pump_01"]

        def Xform "Pump_02" (
            customData = {
                string vendorNote = "keep-me-p2"
            }
        )
        {
            custom string equipmentTag = "P-102"
            custom string displayName = "Discharge Pump B"
            custom string pumpFamily = "CENTRIFUGAL-B"
            custom float flowRate = 12.5
            double3 xformOp:translate.timeSamples = {
                0: (1, 0, 0),
                10: (2, 0, 0),
            }
            uniform token[] xformOpOrder = ["xformOp:translate"]

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }

            def Mesh "Impeller"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
            }
        }

        def Xform "Pump_01" (
            customData = {
                string vendorNote = "keep-me-p1"
            }
        )
        {
            custom string equipmentTag = "P-101"
            custom string displayName = "Feed Pump A"
            custom string pumpFamily = "CENTRIFUGAL-A"
            custom float flowRate = 9.25
            rel material:binding = </World/Materials/Steel>

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }

            def Mesh "Impeller"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
            }
        }
    }

    def Xform "Valves"
    {
        def Xform "Valve_01"
        {
            custom string equipmentTag = "V-201"
            custom string displayName = "Inlet Valve"

            def Mesh "Housing"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }
        }

        def Xform "Valve_02"
        {
            custom string equipmentTag = "V-202"
            custom string displayName = "Outlet Valve"

            def Mesh "Housing"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }
        }
    }

    def Scope "ControlCabinet"
    {
        custom string equipmentTag = "CAB-01"
    }

    def Scope "Materials"
    {
        def Material "Steel"
        {
            custom string materialCode = "STL-316"
        }
    }
}
"#
}

#[test]
fn inspect_proposes_recurring_subtrees_and_selective_apply_enriches_only_selected() {
    let temp = TempDir::new().expect("temp dir");
    let root = write_usda(temp.path(), "plant.usda", plant_two_subtrees_usda());
    let before_bytes = fs::read(&root).expect("read baseline bytes");

    let inspection =
        inspect_generic_adoption_closure(temp.path(), &[root.clone()]).expect("inspect succeeds");

    // Inspection must never modify files on disk.
    assert_eq!(
        fs::read(&root).expect("read bytes after inspect"),
        before_bytes,
        "inspection must be strictly read-only"
    );
    assert!(inspection.writable_prim_count >= 12);
    assert_eq!(inspection.already_adopted_prim_count, 0);

    // Bottom-up analysis should propose both /World/Pumps/* and /World/Valves/*.
    let pump_proposal = inspection
        .proposals
        .iter()
        .find(|p| p.suggested_selector.prim_pattern == "/World/Pumps/*")
        .expect("should propose /World/Pumps/*");
    assert_eq!(pump_proposal.matched_prim_count, 2);
    assert_eq!(pump_proposal.confidence, ProposalConfidence::High);
    assert!(!pump_proposal.evidence.is_empty());
    assert!(
        pump_proposal
            .recommended_id_properties
            .contains(&AdoptionPropertySource::Attribute {
                name: "equipmentTag".to_owned(),
            })
    );

    let valve_proposal = inspection
        .proposals
        .iter()
        .find(|p| p.suggested_selector.prim_pattern == "/World/Valves/*")
        .expect("should propose /World/Valves/*");
    assert_eq!(valve_proposal.matched_prim_count, 2);
    assert_eq!(valve_proposal.confidence, ProposalConfidence::High);

    // Single non-geometric prim with attributes should surface as Uncertain with explanation.
    let cabinet_proposal = inspection
        .proposals
        .iter()
        .find(|p| p.suggested_selector.prim_pattern == "/World/ControlCabinet")
        .expect("should propose single non-geometric prim with attributes");
    assert_eq!(cabinet_proposal.confidence, ProposalConfidence::Uncertain);
    assert!(
        !cabinet_proposal.uncertainty_notes.is_empty(),
        "single-occurrence proposal must explain uncertainty"
    );

    // Float attribute must be surfaced as ineligible with an explicit reason.
    let flow_prop = inspection
        .available_properties
        .iter()
        .find(|prop| {
            prop.source
                == AdoptionPropertySource::Attribute {
                    name: "flowRate".to_owned(),
                }
        })
        .expect("flowRate descriptor present");
    assert!(!flow_prop.eligible_for_identity);
    assert!(flow_prop.ineligibility_reason.is_some());

    // PrimName descriptor must carry an explicit stability caution.
    let prim_name_prop = inspection
        .available_properties
        .iter()
        .find(|prop| prop.source == AdoptionPropertySource::PrimName)
        .expect("PrimName descriptor present");
    assert!(prim_name_prop.eligible_for_identity);
    assert!(prim_name_prop.stability_caution.is_some());

    // User approves ONLY /World/Pumps/*, leaving /World/Valves/* untouched generic.
    let spec = SelectiveAdoptionSpec {
        selectors: vec![pump_proposal.suggested_selector.clone()],
        identity_property: AdoptionPropertySource::Attribute {
            name: "equipmentTag".to_owned(),
        },
        display_name_property: Some(AdoptionPropertySource::Attribute {
            name: "displayName".to_owned(),
        }),
        role: EngineeringRole::Instance,
        type_id_property: Some(AdoptionPropertySource::Attribute {
            name: "pumpFamily".to_owned(),
        }),
    };

    let scope = test_scope();
    let preview = preview_selective_adoption(temp.path(), &[root.clone()], &scope, &spec)
        .expect("preview succeeds");
    assert_eq!(
        fs::read(&root).expect("read bytes after preview"),
        before_bytes,
        "preview must perform zero disk writes"
    );
    assert!(
        preview.conflicts.is_empty(),
        "preview should have no conflicts"
    );
    assert_eq!(preview.to_enrich_count, 2);
    assert_eq!(preview.already_adopted_count, 0);
    assert!(preview.untouched_generic_count >= 9);
    assert!(
        !preview.stability_warnings.is_empty(),
        "preview must always warn that uniqueness does not prove cross-revision stability"
    );
    assert_eq!(preview.matched_prims.len(), 2);
    assert!(
        preview
            .matched_prims
            .iter()
            .all(|prim| prim.status == PrimWriteStatus::WillEnrich && prim.type_id.is_some())
    );

    let baseline_layer = Layer::open(root.to_str().expect("utf-8 path")).expect("open baseline");
    let baseline_spec_count = baseline_layer.data().spec_paths().len();

    let prepared = prepare_selective_adoption(temp.path(), &[root.clone()], &scope, &spec)
        .expect("prepare succeeds");
    assert_eq!(prepared.preview(), &preview);
    let report = prepared
        .apply_to_directory(temp.path(), &[root.clone()], &preview.matched_prim_set_hash)
        .expect("apply succeeds");
    assert_eq!(report.enriched_count, 2);
    assert_eq!(report.already_adopted_count, 0);
    assert_eq!(report.modified_layers, vec!["plant.usda".to_owned()]);

    // Reopen authored layer and verify fidelity:
    // 1. Pumps enriched with customData.nemeton (including verified type_id) + unrelated customData preserved.
    // 2. Valves untouched (no customData.nemeton).
    // 3. Explicit reorder nameChildren and original primChildren order preserved verbatim (no sorting!).
    // 4. Zero synthetic type prim specs created.
    let reopened = Layer::open(root.to_str().expect("utf-8 path")).expect("reopen layer");
    let data = reopened.data();
    assert_eq!(
        data.spec_paths().len(),
        baseline_spec_count,
        "selective adoption must not author any synthetic USD prim or property specs"
    );
    let pumps_path = SdfPath::new("/World/Pumps").expect("valid path");
    let prim_children = data
        .field(&pumps_path, ChildrenKey::PrimChildren.as_str())
        .expect("primChildren exists");
    let Value::TokenVec(children) = prim_children.as_ref() else {
        panic!("expected TokenVec for primChildren");
    };
    let child_names: Vec<&str> = children.iter().map(|t| t.as_str()).collect();
    assert_eq!(
        child_names,
        vec!["Pump_02", "Pump_01"],
        "selective adoption must preserve original authored sibling order without sorting"
    );

    let prim_order = data
        .field(&pumps_path, FieldKey::PrimOrder.as_str())
        .expect("reorder nameChildren preserved");
    let Value::TokenVec(order_tokens) = prim_order.as_ref() else {
        panic!("expected TokenVec for primOrder");
    };
    let order_names: Vec<&str> = order_tokens.iter().map(|t| t.as_str()).collect();
    assert_eq!(order_names, vec!["Pump_02", "Pump_01"]);

    let pump1_path = SdfPath::new("/World/Pumps/Pump_01").expect("valid path");
    let pump1_cd = data
        .field(&pump1_path, FieldKey::CustomData.as_str())
        .expect("pump1 customData");
    let Value::Dictionary(pump1_dict) = pump1_cd.as_ref() else {
        panic!("expected customData dictionary");
    };
    assert_eq!(
        pump1_dict.get("vendorNote"),
        Some(&Value::String("keep-me-p1".to_owned())),
        "unrelated customData must be preserved"
    );
    let Value::Dictionary(nemeton) = pump1_dict
        .get(NEMETON_CUSTOM_DATA_KEY)
        .expect("nemeton dict present")
    else {
        panic!("expected customData.nemeton dictionary");
    };
    assert_eq!(nemeton.get("id"), Some(&Value::String("P-101".to_owned())));
    assert_eq!(
        nemeton.get("source"),
        Some(&Value::String("generic_adoption".to_owned()))
    );
    assert_eq!(
        nemeton.get("role"),
        Some(&Value::String("instance".to_owned()))
    );
    assert_eq!(
        nemeton.get("name"),
        Some(&Value::String("Feed Pump A".to_owned()))
    );
    assert_eq!(
        nemeton.get("type_id"),
        Some(&Value::String("CENTRIFUGAL-A".to_owned()))
    );

    let valve1_path = SdfPath::new("/World/Valves/Valve_01").expect("valid path");
    assert!(
        data.try_field(&valve1_path, FieldKey::CustomData.as_str())
            .expect("read valve customData")
            .is_none(),
        "unselected valves must remain untouched generic"
    );

    // Verify derived semantic extraction cleanly indexes mixed adopted + untouched generic prims
    // and attributes verified metadata types without authoring synthetic USD type prims.
    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(root.to_str().expect("utf-8 path"))
        .expect("open stage");
    let input = DerivedExtractionInput {
        source_scope: scope.clone(),
        source_proof_hash: HashDigest::new([0x42; HashDigest::BYTE_LEN]),
        revision_id: "rev-01".to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(temp.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived =
        extract_derived_index(&stage, &input, &SemanticConfig::default()).expect("derived index");
    assert_eq!(
        derived.engineering_entities.len(),
        2,
        "only the 2 selectively adopted pumps should become engineering entities"
    );
    let expected_key = EngineeringEntityKey::try_new(
        scope.clone(),
        "generic_adoption",
        EngineeringRole::Instance,
        "P-101",
    )
    .expect("valid key");
    let expected_type_a = EngineeringEntityKey::try_new(
        scope.clone(),
        "generic_adoption",
        EngineeringRole::Type,
        "CENTRIFUGAL-A",
    )
    .expect("valid type key A");
    let expected_type_b = EngineeringEntityKey::try_new(
        scope.clone(),
        "generic_adoption",
        EngineeringRole::Type,
        "CENTRIFUGAL-B",
    )
    .expect("valid type key B");
    let pump_record = derived
        .engineering_entities
        .get(&expected_key)
        .expect("adopted pump indexed");
    assert_eq!(pump_record.display_name.as_deref(), Some("Feed Pump A"));
    assert_eq!(pump_record.type_key.as_ref(), Some(&expected_type_a));
    assert_eq!(
        pump_record.type_attribution,
        TypeAttributionStatus::VerifiedInstanceMetadata {
            attribute: "customData.nemeton.type_id".to_owned(),
        }
    );
    assert_eq!(derived.engineering_types.len(), 2);
    assert_eq!(
        derived
            .engineering_types
            .get(&expected_type_a)
            .expect("type A indexed")
            .attribution,
        TypeAttributionStatus::VerifiedInstanceMetadata {
            attribute: "customData.nemeton.type_id".to_owned(),
        }
    );
    assert!(derived.engineering_types.contains_key(&expected_type_b));
    assert!(
        derived
            .physical_occurrences
            .keys()
            .any(|occ| occ.anchor_prim_path().contains("Valve_01")),
        "untouched generic valves must remain indexed as generic occurrences"
    );

    // Verify idempotency: a second preview/apply performs ZERO disk writes.
    let after_first_apply = fs::read(&root).expect("read bytes after first apply");
    let preview2 = preview_selective_adoption(temp.path(), &[root.clone()], &scope, &spec)
        .expect("second preview");
    assert!(preview2.conflicts.is_empty());
    assert_eq!(preview2.to_enrich_count, 0);
    assert_eq!(preview2.already_adopted_count, 2);

    let report2 = prepare_and_apply(
        temp.path(),
        &[root.clone()],
        &scope,
        &spec,
        &preview2.matched_prim_set_hash,
    )
    .expect("second apply idempotent");
    assert_eq!(report2.enriched_count, 0);
    assert_eq!(report2.already_adopted_count, 2);
    assert!(
        report2.modified_layers.is_empty(),
        "idempotent second apply must not modify any layer"
    );
    assert_eq!(
        fs::read(&root).expect("read bytes after second apply"),
        after_first_apply
    );
}

#[test]
fn type_id_omission_and_namespace_conflict_on_type_id_addition() {
    let temp = TempDir::new().expect("temp dir");
    let root = write_usda(temp.path(), "plant.usda", plant_two_subtrees_usda());
    let scope = test_scope();

    // Adopting with type_id_property: None writes no type_id key and leaves derived.engineering_types empty.
    let spec_without_type = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/Pumps".to_owned(),
            prim_pattern: "/World/Pumps/*".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "equipmentTag".to_owned(),
        },
        display_name_property: Some(AdoptionPropertySource::Attribute {
            name: "displayName".to_owned(),
        }),
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let preview =
        preview_selective_adoption(temp.path(), &[root.clone()], &scope, &spec_without_type)
            .expect("preview without type_id");
    assert!(preview.conflicts.is_empty());
    prepare_and_apply(
        temp.path(),
        &[root.clone()],
        &scope,
        &spec_without_type,
        &preview.matched_prim_set_hash,
    )
    .expect("apply without type_id");

    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(root.to_str().expect("utf-8 path"))
        .expect("open stage");
    let input = DerivedExtractionInput {
        source_scope: scope.clone(),
        source_proof_hash: HashDigest::new([0x43; HashDigest::BYTE_LEN]),
        revision_id: "rev-02".to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(temp.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived =
        extract_derived_index(&stage, &input, &SemanticConfig::default()).expect("derived index");
    assert_eq!(derived.engineering_entities.len(), 2);
    assert!(
        derived.engineering_types.is_empty(),
        "adopting without type_id_property must leave engineering_types empty"
    );

    // Re-previewing the already-adopted prims with a newly added type_id_property must
    // fail closed with NamespaceConflict rather than treating them as a silent no-op.
    let spec_adding_type = SelectiveAdoptionSpec {
        type_id_property: Some(AdoptionPropertySource::Attribute {
            name: "pumpFamily".to_owned(),
        }),
        ..spec_without_type
    };
    let conflict_preview =
        preview_selective_adoption(temp.path(), &[root.clone()], &scope, &spec_adding_type)
            .expect("preview adding type_id returns conflict");
    assert!(
        conflict_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::NamespaceConflict),
        "adding type_id_property on already-adopted prim without type_id must fail closed with NamespaceConflict, got {:?}",
        conflict_preview.conflicts
    );
}

#[test]
fn stale_matched_prim_set_hash_is_rejected_with_zero_writes() {
    let temp = TempDir::new().expect("temp dir");
    let root = write_usda(temp.path(), "plant.usda", plant_two_subtrees_usda());
    let before_bytes = fs::read(&root).expect("baseline bytes");
    let scope = test_scope();

    let spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/Pumps".to_owned(),
            prim_pattern: "/World/Pumps/*".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "equipmentTag".to_owned(),
        },
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };

    let stale_hash = HashDigest::new([0x99; HashDigest::BYTE_LEN]);
    let err = prepare_and_apply(temp.path(), &[root.clone()], &scope, &spec, &stale_hash)
        .expect_err("stale hash must fail closed");
    assert!(matches!(err, AdoptionApplyError::StaleMatchSet { .. }));
    assert_eq!(fs::read(&root).expect("bytes unchanged"), before_bytes);
}

#[test]
fn identity_validation_conflicts_fail_closed_with_zero_writes() {
    let temp = TempDir::new().expect("temp dir");
    let usda = r#"#usda 1.0
def Xform "World"
{
    def Xform "DupGroup"
    {
        def Xform "A" { custom string tag = "SAME" }
        def Xform "B" { custom string tag = "SAME" }
    }
    def Xform "MissingGroup"
    {
        def Xform "A" { custom string tag = "OK-1" }
        def Xform "B" { custom string other = "NO-TAG" }
    }
    def Xform "EmptyGroup"
    {
        def Xform "A" { custom string tag = "   " }
    }
    def Xform "BadTypeGroup"
    {
        def Xform "A" { custom float tag = 3.5 }
    }
    def Xform "PreAdopted" (
        customData = {
            dictionary nemeton = {
                string id = "TAKEN-1"
                string role = "instance"
                string source = "generic_adoption"
            }
        }
    ) {}
    def Xform "CrossCollideGroup"
    {
        def Xform "A" { custom string tag = "TAKEN-1" }
    }
    def Xform "NamespaceConflictGroup"
    {
        def Xform "A" (
            customData = {
                dictionary nemeton = {
                    string id = "OLD-ID"
                    string role = "instance"
                    string source = "generic_adoption"
                }
            }
        ) {
            custom string tag = "NEW-ID"
        }
    }
    def Xform "IntIdGroup"
    {
        def Xform "A" { custom int numericId = 101 }
        def Xform "B" { custom int numericId = 102 }
    }
}
"#;
    let root = write_usda(temp.path(), "conflicts.usda", usda);
    let before_bytes = fs::read(&root).expect("baseline bytes");
    let scope = test_scope();

    let cases = [
        (
            "/World/DupGroup",
            "/World/DupGroup/*",
            AdoptionConflictKind::DuplicateIdentity,
        ),
        (
            "/World/MissingGroup",
            "/World/MissingGroup/*",
            AdoptionConflictKind::MissingIdentityProperty,
        ),
        (
            "/World/EmptyGroup",
            "/World/EmptyGroup/*",
            AdoptionConflictKind::EmptyOrInvalidIdentityValue,
        ),
        (
            "/World/BadTypeGroup",
            "/World/BadTypeGroup/*",
            AdoptionConflictKind::InvalidIdentityValueType,
        ),
        (
            "/World/CrossCollideGroup",
            "/World/CrossCollideGroup/*",
            AdoptionConflictKind::DuplicateIdentity,
        ),
        (
            "/World/NamespaceConflictGroup",
            "/World/NamespaceConflictGroup/*",
            AdoptionConflictKind::NamespaceConflict,
        ),
    ];

    for (subtree, pattern, expected_kind) in cases {
        let spec = SelectiveAdoptionSpec {
            selectors: vec![AdoptionSelectorInput {
                subtree_root: subtree.to_owned(),
                prim_pattern: pattern.to_owned(),
                prim_type_filter: None,
            }],
            identity_property: AdoptionPropertySource::Attribute {
                name: "tag".to_owned(),
            },
            display_name_property: None,
            role: EngineeringRole::Instance,
            type_id_property: None,
        };
        let preview = preview_selective_adoption(temp.path(), &[root.clone()], &scope, &spec)
            .expect("preview returns conflicts rather than crashing");
        assert!(
            preview
                .conflicts
                .iter()
                .any(|conflict| conflict.kind == expected_kind),
            "expected {expected_kind:?} for {pattern}, got {:?}",
            preview.conflicts
        );
        let apply_err = prepare_and_apply(
            temp.path(),
            &[root.clone()],
            &scope,
            &spec,
            &preview.matched_prim_set_hash,
        )
        .expect_err("apply must block when conflicts exist");
        assert!(matches!(
            apply_err,
            AdoptionApplyError::BlockingConflicts { .. }
        ));
        assert_eq!(
            fs::read(&root).expect("bytes unchanged"),
            before_bytes,
            "blocked apply must perform zero disk writes"
        );
    }

    // Integer scalar identity attributes are supported and formatted canonically.
    let int_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/IntIdGroup".to_owned(),
            prim_pattern: "/World/IntIdGroup/*".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "numericId".to_owned(),
        },
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let int_preview = preview_selective_adoption(temp.path(), &[root.clone()], &scope, &int_spec)
        .expect("int preview succeeds");
    assert!(int_preview.conflicts.is_empty());
    assert_eq!(int_preview.to_enrich_count, 2);
    let int_report = prepare_and_apply(
        temp.path(),
        &[root.clone()],
        &scope,
        &int_spec,
        &int_preview.matched_prim_set_hash,
    )
    .expect("int apply succeeds");
    assert_eq!(int_report.enriched_count, 2);
}

#[test]
fn prim_name_identity_emits_elevated_warning_and_enforces_uniqueness() {
    let temp = TempDir::new().expect("temp dir");
    let usda = r#"#usda 1.0
def Xform "World"
{
    def Xform "ZoneA"
    {
        def Xform "Unit_01" {}
        def Xform "Unit_02" {}
    }
    def Xform "ZoneB"
    {
        def Xform "Unit_01" {}
    }
}
"#;
    let root = write_usda(temp.path(), "prim_names.usda", usda);
    let scope = test_scope();

    // Selecting ZoneA/* has unique prim names -> succeeds with elevated warning.
    let unique_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/ZoneA".to_owned(),
            prim_pattern: "/World/ZoneA/*".to_owned(),
            prim_type_filter: None,
        }],
        identity_property: AdoptionPropertySource::PrimName,
        display_name_property: Some(AdoptionPropertySource::PrimName),
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let preview = preview_selective_adoption(temp.path(), &[root.clone()], &scope, &unique_spec)
        .expect("prim name preview");
    assert!(preview.conflicts.is_empty());
    assert!(
        preview.stability_warnings.len() >= 2,
        "PrimName must emit both general and elevated hierarchy-dependency stability warnings"
    );
    assert!(
        preview
            .stability_warnings
            .iter()
            .any(|warning| warning.contains("Prim name")),
        "expected explicit PrimName warning"
    );

    // Selecting /World/*/* collides on duplicate prim name "Unit_01" across ZoneA and ZoneB.
    let colliding_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World".to_owned(),
            prim_pattern: "/World/*/*".to_owned(),
            prim_type_filter: None,
        }],
        identity_property: AdoptionPropertySource::PrimName,
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let colliding_preview =
        preview_selective_adoption(temp.path(), &[root.clone()], &scope, &colliding_spec)
            .expect("colliding prim name preview");
    assert!(
        colliding_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::DuplicateIdentity),
        "duplicate prim names must fail closed"
    );

    let report = prepare_and_apply(
        temp.path(),
        &[root.clone()],
        &scope,
        &unique_spec,
        &preview.matched_prim_set_hash,
    )
    .expect("unique prim names apply");
    assert_eq!(report.enriched_count, 2);
}

#[test]
fn read_only_references_proxies_prototypes_classes_and_overs_fail_closed() {
    let temp = TempDir::new().expect("temp dir");
    let external = write_usda(
        temp.path(),
        "external/vendor_lib.usda",
        r#"#usda 1.0
def Xform "VendorPart"
{
    custom string tag = "EXT-01"
    def Mesh "SubMesh"
    {
        custom string tag = "EXT-MESH"
    }
}
"#,
    );
    let external_before = fs::read(&external).expect("external baseline bytes");

    let root = write_usda(
        temp.path(),
        "assembly.usda",
        r#"#usda 1.0
def Xform "World"
{
    def Xform "RefHolder" (
        prepend references = @./external/vendor_lib.usda@</VendorPart>
    )
    {
    }

    def Xform "InstBolt" (
        instanceable = true
        prepend references = </Prototypes/Bolt>
    )
    {
        custom string tag = "BOLT-INST-1"
    }

    over "ExternalOverride"
    {
        custom string tag = "OVER-1"
    }
}

class Xform "BaseTemplate"
{
    custom string tag = "CLASS-1"
    def Xform "ChildInClass"
    {
        custom string tag = "CLASS-CHILD"
    }
}

def Scope "Prototypes"
{
    def Xform "Bolt"
    {
        custom string tag = "PROTO-BOLT"
        def Mesh "Head"
        {
            custom string tag = "PROTO-HEAD"
        }
    }
}
"#,
    );
    let root_before = fs::read(&root).expect("root baseline bytes");
    let owned_layers = vec![root.clone()];
    let scope = test_scope();

    let inspection =
        inspect_generic_adoption_closure(temp.path(), &owned_layers).expect("inspect assembly");
    assert!(
        inspection.read_only_or_proxy_prim_count >= 5,
        "external ref child, instance proxy, class, prototype, and over must be classified read-only"
    );

    let blocked_cases = [
        (
            "/World/RefHolder",
            "/World/RefHolder/SubMesh",
            AdoptionConflictKind::ReadOnlyOrNonOwnedLayer,
        ),
        (
            "/World/InstBolt",
            "/World/InstBolt/Head",
            AdoptionConflictKind::PrototypeOrProxyPrim,
        ),
        (
            "/Prototypes",
            "/Prototypes/Bolt",
            AdoptionConflictKind::PrototypeOrProxyPrim,
        ),
        (
            "/BaseTemplate",
            "/BaseTemplate/ChildInClass",
            AdoptionConflictKind::PrototypeOrProxyPrim,
        ),
        (
            "/World",
            "/World/ExternalOverride",
            AdoptionConflictKind::NonDefPrimSpec,
        ),
    ];

    for (subtree, pattern, expected_kind) in blocked_cases {
        let spec = SelectiveAdoptionSpec {
            selectors: vec![AdoptionSelectorInput {
                subtree_root: subtree.to_owned(),
                prim_pattern: pattern.to_owned(),
                prim_type_filter: None,
            }],
            identity_property: AdoptionPropertySource::Attribute {
                name: "tag".to_owned(),
            },
            display_name_property: None,
            role: EngineeringRole::Instance,
            type_id_property: None,
        };
        let preview = preview_selective_adoption(temp.path(), &owned_layers, &scope, &spec)
            .expect("preview completes with structured conflict");
        assert!(
            preview.conflicts.iter().any(|c| c.kind == expected_kind),
            "expected {expected_kind:?} for {pattern}, got {:?}",
            preview.conflicts
        );
        let err = prepare_and_apply(
            temp.path(),
            &owned_layers,
            &scope,
            &spec,
            &preview.matched_prim_set_hash,
        )
        .expect_err("apply must block");
        assert!(matches!(err, AdoptionApplyError::BlockingConflicts { .. }));
    }

    assert_eq!(
        fs::read(&root).expect("root untouched after blocked runs"),
        root_before,
        "blocked runs must never modify owned root layer"
    );

    // Verify concrete instanceable prim (/World/InstBolt) IS writable and adoptable
    // while its proxy child (/World/InstBolt/Head) remains blocked above.
    let inst_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/InstBolt".to_owned(),
            prim_pattern: "/World/InstBolt".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "tag".to_owned(),
        },
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let inst_preview = preview_selective_adoption(temp.path(), &owned_layers, &scope, &inst_spec)
        .expect("concrete instanceable prim preview succeeds");
    assert!(
        inst_preview.conflicts.is_empty(),
        "concrete instanceable prim should be adoptable, got {:?}",
        inst_preview.conflicts
    );
    assert_eq!(inst_preview.to_enrich_count, 1);
    let inst_report = prepare_and_apply(
        temp.path(),
        &owned_layers,
        &scope,
        &inst_spec,
        &inst_preview.matched_prim_set_hash,
    )
    .expect("concrete instanceable prim apply succeeds");
    assert_eq!(inst_report.enriched_count, 1);

    assert_eq!(
        fs::read(&external).expect("external untouched"),
        external_before,
        "referenced external file must never be modified"
    );
}

#[test]
fn multi_layer_sublayer_adoption_and_type_role_leave_unmodified_layers_untouched() {
    let temp = TempDir::new().expect("temp dir");
    let sub = write_usda(
        temp.path(),
        "sub_pumps.usda",
        r#"#usda 1.0
def Xform "World"
{
    def Xform "SubPumps"
    {
        def Xform "Pump_A" { custom string tag = "SP-01" }
        def Xform "Pump_B" { custom string tag = "SP-02" }
    }
}
"#,
    );
    let root = write_usda(
        temp.path(),
        "root.usda",
        r#"#usda 1.0
(
    subLayers = [
        @./sub_pumps.usda@
    ]
)

def Xform "World"
{
    def Scope "Types"
    {
        def Xform "PumpTypeA" { custom string typeCode = "TYPE-A" }
    }
}
"#,
    );
    let root_before = fs::read(&root).expect("root bytes");
    let owned_layers = vec![root.clone(), sub.clone()];
    let scope = test_scope();

    // Adopting /World/SubPumps/* should write ONLY sub_pumps.usda and leave root.usda untouched.
    let sub_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/SubPumps".to_owned(),
            prim_pattern: "/World/SubPumps/*".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "tag".to_owned(),
        },
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let sub_preview = preview_selective_adoption(temp.path(), &owned_layers, &scope, &sub_spec)
        .expect("sublayer preview");
    assert!(sub_preview.conflicts.is_empty());
    assert_eq!(sub_preview.to_enrich_count, 2);

    let sub_report = prepare_and_apply(
        temp.path(),
        &owned_layers,
        &scope,
        &sub_spec,
        &sub_preview.matched_prim_set_hash,
    )
    .expect("sublayer apply");
    assert_eq!(
        sub_report.modified_layers,
        vec!["sub_pumps.usda".to_owned()]
    );
    assert_eq!(
        fs::read(&root).expect("root untouched"),
        root_before,
        "unmodified owned root layer must stay byte-identical on disk"
    );

    // Adopting /World/Types/* with EngineeringRole::Type indexes cleanly into engineering_types.
    let type_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/Types".to_owned(),
            prim_pattern: "/World/Types/*".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "typeCode".to_owned(),
        },
        display_name_property: Some(AdoptionPropertySource::PrimName),
        role: EngineeringRole::Type,
        type_id_property: Some(AdoptionPropertySource::Attribute {
            name: "ignoredForType".to_owned(),
        }),
    };
    let type_preview = preview_selective_adoption(temp.path(), &owned_layers, &scope, &type_spec)
        .expect("type role preview");
    assert!(type_preview.conflicts.is_empty());
    assert!(
        type_preview
            .diagnostics
            .iter()
            .any(|diag| diag.code == "type_id_property_ignored_for_type_role")
    );
    let type_report = prepare_and_apply(
        temp.path(),
        &owned_layers,
        &scope,
        &type_spec,
        &type_preview.matched_prim_set_hash,
    )
    .expect("type role apply");
    assert_eq!(type_report.enriched_count, 1);

    // Preview with no matching prims or invalid selector returns structured conflicts without error.
    let empty_match_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World".to_owned(),
            prim_pattern: "/World/DoesNotExist/*".to_owned(),
            prim_type_filter: None,
        }],
        identity_property: AdoptionPropertySource::PrimName,
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let empty_preview =
        preview_selective_adoption(temp.path(), &owned_layers, &scope, &empty_match_spec)
            .expect("no-match preview");
    assert!(
        empty_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::NoMatchingPrims)
    );

    let invalid_sel_spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/SubPumps".to_owned(),
            prim_pattern: "/World/Types/*".to_owned(),
            prim_type_filter: None,
        }],
        identity_property: AdoptionPropertySource::PrimName,
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };
    let invalid_preview =
        preview_selective_adoption(temp.path(), &owned_layers, &scope, &invalid_sel_spec)
            .expect("invalid selector preview");
    assert!(
        invalid_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::InvalidSelector)
    );
}

#[test]
fn prepared_plan_applies_single_pass_to_staged_copy_without_mutating_source() {
    let source_dir = TempDir::new().expect("source dir");
    let staged_dir = TempDir::new().expect("staged dir");

    let source_root = write_usda(source_dir.path(), "plant.usda", plant_two_subtrees_usda());
    let staged_root = write_usda(staged_dir.path(), "plant.usda", plant_two_subtrees_usda());
    let source_before = fs::read(&source_root).expect("source bytes");
    let scope = test_scope();

    let spec = SelectiveAdoptionSpec {
        selectors: vec![AdoptionSelectorInput {
            subtree_root: "/World/Pumps".to_owned(),
            prim_pattern: "/World/Pumps/*".to_owned(),
            prim_type_filter: Some("Xform".to_owned()),
        }],
        identity_property: AdoptionPropertySource::Attribute {
            name: "equipmentTag".to_owned(),
        },
        display_name_property: Some(AdoptionPropertySource::Attribute {
            name: "displayName".to_owned(),
        }),
        role: EngineeringRole::Instance,
        type_id_property: None,
    };

    let prepared =
        prepare_selective_adoption(source_dir.path(), &[source_root.clone()], &scope, &spec)
            .expect("prepare on source dir");
    let match_hash = prepared.preview().matched_prim_set_hash;
    assert_eq!(prepared.preview().to_enrich_count, 2);

    let report = prepared
        .apply_to_directory(staged_dir.path(), &[staged_root.clone()], &match_hash)
        .expect("apply directly to staged copy");
    assert_eq!(report.enriched_count, 2);
    assert_eq!(report.modified_layers, vec!["plant.usda".to_owned()]);
    assert_eq!(
        fs::read(&source_root).expect("source unchanged"),
        source_before,
        "applying to staged copy must leave source closure untouched"
    );

    let staged_layer =
        Layer::open(staged_root.to_str().expect("utf-8 staged path")).expect("open staged layer");
    let pump1_path = SdfPath::new("/World/Pumps/Pump_01").expect("valid path");
    let Value::Dictionary(cd) = staged_layer
        .data()
        .field(&pump1_path, FieldKey::CustomData.as_str())
        .expect("customData on staged layer")
        .into_owned()
    else {
        panic!("expected customData dictionary");
    };
    assert!(cd.contains_key(NEMETON_CUSTOM_DATA_KEY));

    // Verify canonical stability warning helper matches preview behavior.
    let attr_warnings = adoption_stability_warnings(&AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    });
    assert_eq!(attr_warnings.len(), 1);
    let prim_name_warnings = adoption_stability_warnings(&AdoptionPropertySource::PrimName);
    assert_eq!(prim_name_warnings.len(), 2);
}

#[test]
fn preexisting_duplicate_nemeton_identities_surface_during_preview() {
    let temp = TempDir::new().expect("temp dir");
    let usda = r#"#usda 1.0
def Xform "World"
{
    def Xform "DupA" (
        customData = {
            dictionary nemeton = {
                string id = "DUP-1"
                string role = "instance"
                string source = "generic_adoption"
            }
        }
    )
    {
        custom string tag = "DUP-1"
    }

    def Xform "DupB" (
        customData = {
            dictionary nemeton = {
                string id = "DUP-1"
                string role = "instance"
                string source = "generic_adoption"
            }
        }
    )
    {
        custom string tag = "DUP-1"
    }

    def Xform "FreshC"
    {
        custom string tag = "FRESH-1"
    }
}
"#;
    let root = write_usda(temp.path(), "preexisting_dup.usda", usda);
    let scope = test_scope();

    // Selecting only /World/DupA and /World/FreshC must still detect that /World/DupB
    // already claims the exact same DUP-1 identity.
    let spec = SelectiveAdoptionSpec {
        selectors: vec![
            AdoptionSelectorInput {
                subtree_root: "/World/DupA".to_owned(),
                prim_pattern: "/World/DupA".to_owned(),
                prim_type_filter: None,
            },
            AdoptionSelectorInput {
                subtree_root: "/World/FreshC".to_owned(),
                prim_pattern: "/World/FreshC".to_owned(),
                prim_type_filter: None,
            },
        ],
        identity_property: AdoptionPropertySource::Attribute {
            name: "tag".to_owned(),
        },
        display_name_property: None,
        role: EngineeringRole::Instance,
        type_id_property: None,
    };

    let preview = preview_selective_adoption(temp.path(), &[root], &scope, &spec)
        .expect("preview catches pre-existing duplicate");
    assert!(
        preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::DuplicateIdentity
                && c.prim_path.as_deref() == Some("/World/DupA")),
        "pre-existing duplicate identity on /World/DupB must surface as DuplicateIdentity for /World/DupA, got {:?}",
        preview.conflicts
    );
}

#[test]
fn stronger_owned_over_layer_shadowing_identity_or_nemeton_fails_closed() {
    let temp = TempDir::new().expect("temp dir");
    let sub = write_usda(
        temp.path(),
        "sub.usda",
        r#"#usda 1.0
def Xform "World"
{
    def Xform "ShadowAttr" { custom string tag = "WEAK-1" }
    def Xform "ShadowNemeton" { custom string tag = "WEAK-2" }
}
"#,
    );
    let root = write_usda(
        temp.path(),
        "root.usda",
        r#"#usda 1.0
(
    subLayers = [
        @./sub.usda@
    ]
)

over "World"
{
    over "ShadowAttr"
    {
        custom string tag = "STRONG-1"
    }

    over "ShadowNemeton" (
        customData = {
            dictionary nemeton = {
                string id = "STRONG-2"
                string role = "instance"
                string source = "generic_adoption"
            }
        }
    )
    {
    }
}
"#,
    );
    let owned_layers = vec![root, sub];
    let scope = test_scope();

    for prim_path in ["/World/ShadowAttr", "/World/ShadowNemeton"] {
        let spec = SelectiveAdoptionSpec {
            selectors: vec![AdoptionSelectorInput {
                subtree_root: prim_path.to_owned(),
                prim_pattern: prim_path.to_owned(),
                prim_type_filter: None,
            }],
            identity_property: AdoptionPropertySource::Attribute {
                name: "tag".to_owned(),
            },
            display_name_property: None,
            role: EngineeringRole::Instance,
            type_id_property: None,
        };
        let preview = preview_selective_adoption(temp.path(), &owned_layers, &scope, &spec)
            .expect("preview detects stronger over conflict");
        assert!(
            preview
                .conflicts
                .iter()
                .any(|c| c.kind == AdoptionConflictKind::NamespaceConflict
                    && c.prim_path.as_deref() == Some(prim_path)),
            "expected NamespaceConflict for stronger owned over on {prim_path}, got {:?}",
            preview.conflicts
        );
    }
}
