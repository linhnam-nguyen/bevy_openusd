use std::collections::BTreeSet;
use std::path::PathBuf;

use openusd::sdf::{
    AbstractData, ChildrenKey, Data, FieldKey, Path as SdfPath, SpecType, Specifier,
};
use openusd::tf::Token;
use openusd::vt::Value;

use super::{NormalizationContext, plan_layer_normalization};
use crate::profile::enrichment::EnrichmentError;
use crate::profile::enrichment::confinement::OwnedLayerTarget;
use crate::profile::schema::ValidatedEngineeringProfile;

const HOOPS_PROFILE_JSON: &str = include_str!("../../../../import_profiles/revit_hoops_cad.json");

fn sample_target() -> OwnedLayerTarget {
    OwnedLayerTarget {
        path: PathBuf::from("model.usda"),
        path_str: "model.usda".to_owned(),
        rel_posix: "model.usda".to_owned(),
    }
}

fn base_root_with_prim(prim_name: &'static str) -> Data {
    let mut data = Data::rooted();
    data.set_field(
        &SdfPath::abs_root(),
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new(prim_name)]),
    );
    let prim_path = SdfPath::abs_root()
        .append_child(prim_name)
        .expect("valid prim name");
    let spec = data.create_spec(prim_path, SpecType::Prim);
    spec.add(FieldKey::Specifier, Value::Specifier(Specifier::Def));
    spec.add(FieldKey::TypeName, Value::Token(Token::new("Xform")));
    data
}

fn run_plan(data: &Data) -> Result<super::LayerNormalizationPlan, EnrichmentError> {
    let validated = ValidatedEngineeringProfile::from_json_str(HOOPS_PROFILE_JSON)
        .expect("built-in profile must validate");
    let mut all_specs = data.spec_paths();
    all_specs.sort();
    let class_subtrees = BTreeSet::new();
    let prototype_prefixes = BTreeSet::new();
    let context = NormalizationContext {
        profile: validated.profile(),
        permit_safe_sibling_sort: true,
        class_subtrees: &class_subtrees,
        prototype_prefixes: &prototype_prefixes,
    };
    plan_layer_normalization(&sample_target(), data, &all_specs, &context)
}

#[test]
fn duplicate_child_token_in_prim_children_fails_closed() {
    let mut data = base_root_with_prim("Root");
    let root = SdfPath::new("/Root").expect("valid path");
    let child_a = SdfPath::new("/Root/ChildA").expect("valid path");
    let spec_a = data.create_spec(child_a, SpecType::Prim);
    spec_a.add(FieldKey::Specifier, Value::Specifier(Specifier::Def));
    data.set_field(
        &root,
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new("ChildA"), Token::new("ChildA")]),
    );

    let err = run_plan(&data)
        .err()
        .expect("duplicate primChildren token must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("duplicate")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn dangling_missing_child_token_in_prim_children_fails_closed() {
    let mut data = base_root_with_prim("Root");
    let root = SdfPath::new("/Root").expect("valid path");
    let child_a = SdfPath::new("/Root/ChildA").expect("valid path");
    let spec_a = data.create_spec(child_a, SpecType::Prim);
    spec_a.add(FieldKey::Specifier, Value::Specifier(Specifier::Def));
    data.set_field(
        &root,
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new("ChildA"), Token::new("MissingGhost")]),
    );

    let err = run_plan(&data)
        .err()
        .expect("dangling primChildren token must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("MissingGhost")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn non_prim_spec_at_child_path_in_prim_children_fails_closed() {
    let mut data = base_root_with_prim("Root");
    let root = SdfPath::new("/Root").expect("valid path");
    let wrong_spec_path = SdfPath::new("/Root/NotAPrim").expect("valid path");
    data.create_spec(wrong_spec_path, SpecType::Attribute);
    data.set_field(
        &root,
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new("NotAPrim")]),
    );

    let err = run_plan(&data)
        .err()
        .expect("non-Prim spec referenced by primChildren must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("not a Prim")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn authored_child_prim_omitted_from_prim_children_fails_closed() {
    let mut data = base_root_with_prim("Root");
    let root = SdfPath::new("/Root").expect("valid path");
    let child_a = SdfPath::new("/Root/ChildA").expect("valid path");
    let spec_a = data.create_spec(child_a, SpecType::Prim);
    spec_a.add(FieldKey::Specifier, Value::Specifier(Specifier::Def));
    let child_b = SdfPath::new("/Root/ChildB").expect("valid path");
    let spec_b = data.create_spec(child_b, SpecType::Prim);
    spec_b.add(FieldKey::Specifier, Value::Specifier(Specifier::Def));

    // Only ChildA is listed in primChildren; ChildB is omitted.
    data.set_field(
        &root,
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new("ChildA")]),
    );

    let err = run_plan(&data)
        .err()
        .expect("authored child omitted from primChildren must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("ChildB")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn authored_child_prim_with_no_prim_children_field_on_parent_fails_closed() {
    let mut data = base_root_with_prim("Root");
    let child_a = SdfPath::new("/Root/ChildA").expect("valid path");
    let spec_a = data.create_spec(child_a, SpecType::Prim);
    spec_a.add(FieldKey::Specifier, Value::Specifier(Specifier::Def));

    let err = run_plan(&data)
        .err()
        .expect("authored child without parent primChildren list must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("no primChildren list")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn empty_or_invalid_child_token_in_prim_children_fails_closed() {
    let mut data = base_root_with_prim("Root");
    let root = SdfPath::new("/Root").expect("valid path");
    data.set_field(
        &root,
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new("")]),
    );

    let err = run_plan(&data)
        .err()
        .expect("empty child name in primChildren must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("empty")
        ),
        "unexpected error: {err:?}"
    );

    data.set_field(
        &root,
        ChildrenKey::PrimChildren.as_str(),
        Value::TokenVec(vec![Token::new("123invalid")]),
    );
    let invalid_err = run_plan(&data)
        .err()
        .expect("invalid identifier child name in primChildren must fail closed");
    assert!(
        matches!(
            invalid_err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, ref reason, .. }
                if parent_path == "/Root" && reason.contains("invalid child name")
        ),
        "unexpected error: {invalid_err:?}"
    );
}
