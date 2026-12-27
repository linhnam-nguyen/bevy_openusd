use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use openusd::sdf::{ChildrenKey, Data, Layer, Path as SdfPath};
use openusd::tf::Token;
use openusd::vt::{Dictionary, Value};
use tempfile::TempDir;
use usd_model::{EngineeringEntityKey, EngineeringRole, SourceDocumentScope};

use super::{
    ExpectedEnrichedPrim, LayerPlan, capture_composed_stage_snapshot,
    verify_composed_stage_round_trip, verify_layer_round_trip, verify_unedited_layer_identities,
};
use crate::profile::enrichment::EnrichmentError;
use crate::profile::enrichment::confinement::OwnedLayerTarget;

fn target_for(path: &Path, rel_posix: &str) -> OwnedLayerTarget {
    OwnedLayerTarget {
        path: path.to_path_buf(),
        path_str: path.to_str().expect("UTF-8 test path").to_owned(),
        rel_posix: rel_posix.to_owned(),
    }
}

fn scope(id: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(id).expect("valid scope")
}

fn baseline_usda() -> &'static str {
    r#"#usda 1.0
(
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Child_A" (
        customData = {
            string vendorTag = "keep"
        }
        kind = "component"
    )
    {
        custom double length = 42
    }

    def Xform "Child_B" (
        kind = "component"
    )
    {
        custom string note = "original"
    }
}
"#
}

fn build_plan_from_layer(layer: &Layer, doc_scope: &SourceDocumentScope) -> LayerPlan {
    let baseline_data =
        Data::from_abstract(layer.data()).expect("snapshot baseline data from test layer");

    let mut expected_prim_children = BTreeMap::new();
    expected_prim_children.insert(SdfPath::abs_root(), vec![Token::new("Root")]);
    expected_prim_children.insert(
        SdfPath::new("/Root").expect("valid path"),
        vec![Token::new("Child_A"), Token::new("Child_B")],
    );

    let eng_key = EngineeringEntityKey::try_new(
        doc_scope.clone(),
        "revit",
        EngineeringRole::Instance,
        "verify-id-1",
    )
    .expect("valid key");
    let mut nemeton = Dictionary::new();
    nemeton.insert("id".to_owned(), Value::String("verify-id-1".to_owned()));
    nemeton.insert("source".to_owned(), Value::String("revit".to_owned()));
    nemeton.insert("role".to_owned(), Value::String("instance".to_owned()));

    let mut unrelated = HashMap::new();
    unrelated.insert("vendorTag".to_owned(), Value::String("keep".to_owned()));

    LayerPlan {
        baseline_data: Some(baseline_data),
        expected_prim_children,
        planned_prim_children_edits: Vec::new(),
        planned_custom_data_edits: Vec::new(),
        expected_prims: vec![ExpectedEnrichedPrim {
            prim_path: SdfPath::new("/Root/Child_A").expect("valid path"),
            expected_nemeton: nemeton,
            expected_unrelated_custom_data: unrelated,
            expected_entity_key: eng_key.to_entity_key(),
        }],
        expected_removed_prims: Vec::new(),
    }
}

fn enriched_usda_matching_plan() -> String {
    r#"#usda 1.0
(
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Child_A" (
        customData = {
            dictionary nemeton = {
                string id = "verify-id-1"
                string role = "instance"
                string source = "revit"
            }
            string vendorTag = "keep"
        }
        kind = "component"
    )
    {
        custom double length = 42
    }

    def Xform "Child_B" (
        kind = "component"
    )
    {
        custom string note = "original"
    }
}
"#
    .to_owned()
}

#[test]
fn verify_layer_round_trip_rejects_added_dropped_mutated_fields_and_wrong_children() {
    let dir = TempDir::new().expect("tempdir");
    let layer_path = dir.path().join("model.usda");
    fs::write(&layer_path, baseline_usda()).expect("write baseline");

    let target = target_for(&layer_path, "model.usda");
    let doc_scope = scope("verify-layer-doc");
    let baseline_layer = Layer::open(&target.path_str).expect("open baseline");
    let plan = build_plan_from_layer(&baseline_layer, &doc_scope);

    // Control: matching enriched layer passes cleanly.
    let valid_text = enriched_usda_matching_plan();
    fs::write(&layer_path, &valid_text).expect("write valid enriched");
    verify_layer_round_trip(&target, &plan, &doc_scope, &mut BTreeSet::new())
        .expect("matching enriched layer must pass round-trip verification");

    // 1. Unexpected added field on non-enriched prim (/Root/Child_B gets customData).
    let added_field = valid_text.replacen(
        "    def Xform \"Child_B\" (\n        kind = \"component\"",
        "    def Xform \"Child_B\" (\n        customData = {\n            string rogue = \"bad\"\n        }\n        kind = \"component\"",
        1,
    );
    fs::write(&layer_path, &added_field).expect("write added field");
    let err = verify_layer_round_trip(&target, &plan, &doc_scope, &mut BTreeSet::new())
        .expect_err("unexpected added field must fail round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("unexpected new authored field 'customData'")
        ),
        "unexpected error: {err:?}"
    );

    // 2. Dropped preserved field (kind removed from /Root/Child_B).
    let dropped_field = valid_text.replacen(
        "    def Xform \"Child_B\" (\n        kind = \"component\"\n    )",
        "    def Xform \"Child_B\"",
        1,
    );
    fs::write(&layer_path, &dropped_field).expect("write dropped field");
    let err = verify_layer_round_trip(&target, &plan, &doc_scope, &mut BTreeSet::new())
        .expect_err("dropped preserved field must fail round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("authored field 'kind' was dropped")
        ),
        "unexpected error: {err:?}"
    );

    // 3. Mutated preserved attribute default value (length changed from 42 to 99).
    let mutated_attr =
        valid_text.replacen("custom double length = 42", "custom double length = 99", 1);
    fs::write(&layer_path, &mutated_attr).expect("write mutated attr");
    let err = verify_layer_round_trip(&target, &plan, &doc_scope, &mut BTreeSet::new())
        .expect_err("mutated attribute value must fail round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("authored field 'default'") && reason.contains("changed")
        ),
        "unexpected error: {err:?}"
    );

    // 4. Mutated unrelated customData value on enriched prim (/Root/Child_A).
    let mutated_custom_data = valid_text.replacen(
        "string vendorTag = \"keep\"",
        "string vendorTag = \"corrupted\"",
        1,
    );
    fs::write(&layer_path, &mutated_custom_data).expect("write mutated customData");
    let err = verify_layer_round_trip(&target, &plan, &doc_scope, &mut BTreeSet::new())
        .expect_err("mutated unrelated customData must fail round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("unrelated customData key 'vendorTag' was not preserved")
        ),
        "unexpected error: {err:?}"
    );

    // 5. Mismatched primChildren order (Child_B declared before Child_A).
    let swapped_children = r#"#usda 1.0
(
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Child_B" (
        kind = "component"
    )
    {
        custom string note = "original"
    }

    def Xform "Child_A" (
        customData = {
            dictionary nemeton = {
                string id = "verify-id-1"
                string role = "instance"
                string source = "revit"
            }
            string vendorTag = "keep"
        }
        kind = "component"
    )
    {
        custom double length = 42
    }
}
"#;
    fs::write(&layer_path, swapped_children).expect("write swapped children");
    let err = verify_layer_round_trip(&target, &plan, &doc_scope, &mut BTreeSet::new())
        .expect_err("wrong primChildren order must fail round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains(ChildrenKey::PrimChildren.as_str())
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn verify_composed_stage_round_trip_rejects_prim_type_kind_and_diagnostic_drift() {
    let dir = TempDir::new().expect("tempdir");
    let root_path = dir.path().join("root.usda");
    fs::write(&root_path, baseline_usda()).expect("write baseline root");
    let target = target_for(&root_path, "root.usda");

    let baseline = capture_composed_stage_snapshot(dir.path(), &target)
        .expect("baseline composed stage must capture cleanly");

    // Control: identical stage passes.
    verify_composed_stage_round_trip(dir.path(), &target, &baseline)
        .expect("unchanged composed stage must pass");

    // 1. Altered composed prim kind.
    let changed_kind = baseline_usda().replacen(
        "    def Xform \"Child_B\" (\n        kind = \"component\"",
        "    def Xform \"Child_B\" (\n        kind = \"group\"",
        1,
    );
    fs::write(&root_path, &changed_kind).expect("write changed kind");
    let err = verify_composed_stage_round_trip(dir.path(), &target, &baseline)
        .expect_err("changed composed kind must fail stage round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("composed stage prim set, typeName, or kind changed")
        ),
        "unexpected error: {err:?}"
    );

    // 2. Altered composed prim typeName.
    let changed_type =
        baseline_usda().replacen("def Xform \"Child_B\"", "def Scope \"Child_B\"", 1);
    fs::write(&root_path, &changed_type).expect("write changed typeName");
    let err = verify_composed_stage_round_trip(dir.path(), &target, &baseline)
        .expect_err("changed composed typeName must fail stage round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("composed stage prim set, typeName, or kind changed")
        ),
        "unexpected error: {err:?}"
    );

    // 3. Altered composed prim set (added extra child prim).
    let added_prim = baseline_usda().replacen(
        "        custom string note = \"original\"\n    }",
        "        custom string note = \"original\"\n    }\n\n    def Xform \"ExtraPrim\" {}",
        1,
    );
    fs::write(&root_path, &added_prim).expect("write added prim");
    let err = verify_composed_stage_round_trip(dir.path(), &target, &baseline)
        .expect_err("altered composed prim set must fail stage round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("composed stage prim set, typeName, or kind changed")
        ),
        "unexpected error: {err:?}"
    );

    // 4. Altered composition diagnostics (broken external reference added while prim set stays equal).
    let broken_ref = baseline_usda().replacen(
        "    def Xform \"Child_B\" (\n        kind = \"component\"",
        "    def Xform \"Child_B\" (\n        kind = \"component\"\n        prepend references = @./does_not_exist.usda@</Ghost>",
        1,
    );
    fs::write(&root_path, &broken_ref).expect("write broken ref");
    let err = verify_composed_stage_round_trip(dir.path(), &target, &baseline)
        .expect_err("new composition diagnostic must fail stage round-trip verification");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("composed stage diagnostics changed")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn verify_unedited_layer_identities_validates_in_memory_and_rejects_duplicates() {
    let dir = TempDir::new().expect("tempdir");
    let layer_path = dir.path().join("unedited.usda");
    fs::write(&layer_path, enriched_usda_matching_plan()).expect("write enriched");
    let target = target_for(&layer_path, "unedited.usda");
    let doc_scope = scope("verify-unedited-doc");

    let layer = Layer::open(&target.path_str).expect("open layer");
    let plan = build_plan_from_layer(&layer, &doc_scope);

    let mut verified_keys = BTreeSet::new();
    verify_unedited_layer_identities(
        &target,
        layer.data(),
        &plan.expected_prims,
        &doc_scope,
        &mut verified_keys,
    )
    .expect("valid unedited layer identities must pass");
    assert_eq!(verified_keys.len(), 1);

    // Re-verifying with the same key already present must fail closed on duplicate key.
    let dup_err = verify_unedited_layer_identities(
        &target,
        layer.data(),
        &plan.expected_prims,
        &doc_scope,
        &mut verified_keys,
    )
    .expect_err("duplicate EntityKey across layers must fail closed");
    assert!(
        matches!(
            dup_err,
            EnrichmentError::RoundTripVerification { ref reason, .. }
                if reason.contains("duplicate EngineeringEntityKey")
        ),
        "unexpected error: {dup_err:?}"
    );
}
