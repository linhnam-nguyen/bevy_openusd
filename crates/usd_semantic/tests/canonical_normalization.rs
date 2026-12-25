//! Integration tests for deterministic per-layer canonical normalization
//! without altering authored USD semantics.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::Result;
use openusd::sdf::{ChildrenKey, FieldKey, Layer, Path as SdfPath, SpecType};
use openusd::usda::TextWriter;
use openusd::vt::Value;
use tempfile::TempDir;
use usd_model::SourceDocumentScope;
use usd_semantic::{
    EnrichmentError, EnrichmentOutcome, NormalizationSkipReason, ProfileRegistry,
    enrich_canonical_closure,
};

const HOOPS_PROFILE_JSON: &str = include_str!("../../../import_profiles/revit_hoops_cad.json");

fn scope(id: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(id).expect("valid test source scope")
}

fn read_prim_children(layer: &Layer, parent: &str) -> Result<Vec<String>> {
    let path = SdfPath::new(parent)?;
    let value = layer
        .data()
        .try_field(&path, ChildrenKey::PrimChildren.as_str())?;
    let Some(Value::TokenVec(tokens)) = value.as_deref() else {
        return Ok(Vec::new());
    };
    Ok(tokens.iter().map(|t| t.as_str().to_owned()).collect())
}

fn read_token_vec_field(layer: &Layer, path: &str, field: FieldKey) -> Result<Vec<String>> {
    let sdf_path = SdfPath::new(path)?;
    let value = layer.data().try_field(&sdf_path, field.as_str())?;
    let Some(Value::TokenVec(tokens)) = value.as_deref() else {
        return Ok(Vec::new());
    };
    Ok(tokens.iter().map(|t| t.as_str().to_owned()).collect())
}

fn read_all_prim_children(path: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let layer = Layer::open(path.to_str().expect("UTF-8 layer path"))?;
    let data = layer.data();
    let mut result = BTreeMap::new();
    for spec in data.spec_paths() {
        if matches!(
            data.spec_type(&spec),
            Some(SpecType::PseudoRoot | SpecType::Prim | SpecType::Variant)
        ) && let Some(Value::TokenVec(tokens)) = data
            .try_field(&spec, ChildrenKey::PrimChildren.as_str())?
            .as_deref()
        {
            result.insert(
                spec.as_str().to_owned(),
                tokens.iter().map(|t| t.as_str().to_owned()).collect(),
            );
        }
    }
    Ok(result)
}

#[test]
fn simple_unsorted_siblings_converge_to_byte_identical_canonical_usda() -> Result<()> {
    let dir_a = TempDir::new()?;
    let dir_b = TempDir::new()?;

    let layer_a = dir_a.path().join("model.usda");
    let layer_b = dir_b.path().join("model.usda");

    // Equivalent authored content with permuted sibling declaration orders.
    fs::write(
        &layer_a,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Assembly"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "Assembly" (
    kind = "assembly"
)
{
    def Xform "Wall_B" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "aaaa-0002"
        double3 xformOp:translate = (10, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]

        def Mesh "Mesh_Top"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 1), (1, 0, 1), (1, 1, 1)]
        }

        def Mesh "Mesh_Base"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0)]
        }
    }

    def Xform "Wall_A" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "aaaa-0001"
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#,
    )?;

    fs::write(
        &layer_b,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Assembly"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "Assembly" (
    kind = "assembly"
)
{
    def Xform "Wall_A" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "aaaa-0001"
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "Wall_B" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "aaaa-0002"
        double3 xformOp:translate = (10, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]

        def Mesh "Mesh_Base"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0)]
        }

        def Mesh "Mesh_Top"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 1), (1, 0, 1), (1, 1, 1)]
        }
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let shared_scope = scope("convergence-doc");

    let EnrichmentOutcome::Enriched(report_a) = enrich_canonical_closure(
        dir_a.path(),
        std::slice::from_ref(&layer_a),
        &shared_scope,
        Some("rvt"),
        &registry,
    )?
    else {
        panic!("layer_a must match revit_hoops_cad");
    };
    let EnrichmentOutcome::Enriched(report_b) = enrich_canonical_closure(
        dir_b.path(),
        std::slice::from_ref(&layer_b),
        &shared_scope,
        Some("rvt"),
        &registry,
    )?
    else {
        panic!("layer_b must match revit_hoops_cad");
    };

    assert_eq!(report_a.normalized_parents.len(), 2);
    assert!(report_b.normalized_parents.is_empty());
    assert_eq!(
        report_a.normalization_recipe_hash,
        report_b.normalization_recipe_hash
    );

    let reopened_a = Layer::open(layer_a.to_str().expect("UTF-8 path"))?;
    assert_eq!(
        read_prim_children(&reopened_a, "/Assembly")?,
        vec!["Wall_A", "Wall_B"]
    );
    assert_eq!(
        read_prim_children(&reopened_a, "/Assembly/Wall_B")?,
        vec!["Mesh_Base", "Mesh_Top"]
    );

    assert_eq!(
        fs::read(&layer_a)?,
        fs::read(&layer_b)?,
        "equivalent exports with permuted sibling declarations must converge to byte-identical canonical .usda"
    );
    Ok(())
}

#[test]
fn explicit_ordering_and_composition_opinions_are_preserved_with_diagnostics() -> Result<()> {
    let dir = TempDir::new()?;
    let main_layer = dir.path().join("composition.usda");
    fs::write(
        &main_layer,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root_B"
)

reorder rootPrims = ["Root_B", "Root_A"]

def Xform "Root_B" (
    kind = "assembly"
)
{
    def Xform "OrderedParent"
    {
        reorder nameChildren = ["Child_Z", "Child_A"]

        def Xform "Child_Z" {}
        def Xform "Child_A" {}
    }

    def Xform "PropOrderParent"
    {
        reorder properties = ["propB", "propA"]
        custom string propB = "second"
        custom string propA = "first"
        rel targetList = [</Root_B/Target_2>, </Root_B/Target_1>]
        float drivenAttr.connect = [</Root_B/Src_2.out>, </Root_B/Src_1.out>]

        def Xform "Sub_Z" {}
        def Xform "Sub_A" {}
    }

    def Xform "RefParent" (
        prepend references = [</Root_B/RefTarget_2>, </Root_B/RefTarget_1>]
        append references = </Root_B/RefTarget_3>
        delete references = </Root_B/RefTarget_Dead>
    )
    {
        def Xform "RefChild_Z" {}
        def Xform "RefChild_A" {}
    }

    def Xform "PayloadParent" (
        payload = [</Root_B/PayloadTarget_2>, </Root_B/PayloadTarget_1>]
    )
    {
        def Xform "PayChild_Z" {}
        def Xform "PayChild_A" {}
    }

    def Xform "InheritsParent" (
        prepend inherits = </Root_B/BaseClass>
    )
    {
        def Xform "InhChild_Z" {}
        def Xform "InhChild_A" {}
    }

    def Xform "SpecializesParent" (
        prepend specializes = </Root_B/BaseClass>
    )
    {
        def Xform "SpecChild_Z" {}
        def Xform "SpecChild_A" {}
    }

    def Xform "VariantParent" (
        variants = {
            string mode = "fast"
        }
        prepend variantSets = "mode"
    )
    {
        def Xform "VarParentChild_Z" {}
        def Xform "VarParentChild_A" {}

        variantSet "mode" = {
            "fast" {
                def Xform "VarBody_Z"
                {
                    def Xform "Nested_Z" {}
                    def Xform "Nested_A" {}
                }
                def Xform "VarBody_A" {}
            }
        }
    }

    def Xform "IdentifiedWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "comp-0001"
    }

    def Xform "Target_1" {}
    def Xform "Target_2" {}
    def Xform "Src_1" { float out = 1 }
    def Xform "Src_2" { float out = 2 }
    def Xform "RefTarget_1" {}
    def Xform "RefTarget_2" {}
    def Xform "RefTarget_3" {}
    def Xform "PayloadTarget_1" {}
    def Xform "PayloadTarget_2" {}
    class Xform "BaseClass" {}
}

def Xform "Root_A" {}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let EnrichmentOutcome::Enriched(report) = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&main_layer),
        &scope("composition-doc"),
        None,
        &registry,
    )?
    else {
        panic!("layer must match revit_hoops_cad");
    };

    let reopened = Layer::open(main_layer.to_str().expect("UTF-8 path"))?;

    // Pseudo-root with explicit reorder rootPrims stays untouched.
    assert_eq!(
        read_prim_children(&reopened, "/")?,
        vec!["Root_B", "Root_A"]
    );
    assert_eq!(
        read_token_vec_field(&reopened, "/", FieldKey::PrimOrder)?,
        vec!["Root_B", "Root_A"]
    );

    // Prim with explicit reorder nameChildren stays untouched.
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/OrderedParent")?,
        vec!["Child_Z", "Child_A"]
    );
    assert_eq!(
        read_token_vec_field(&reopened, "/Root_B/OrderedParent", FieldKey::PrimOrder)?,
        vec!["Child_Z", "Child_A"]
    );

    // Parent with reorder properties sorts its safe child prims while keeping
    // propertyOrder, relationship targets, and connection paths verbatim.
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/PropOrderParent")?,
        vec!["Sub_A", "Sub_Z"]
    );
    assert_eq!(
        read_token_vec_field(
            &reopened,
            "/Root_B/PropOrderParent",
            FieldKey::PropertyOrder
        )?,
        vec!["propB", "propA"]
    );
    let target_paths = reopened.data().try_field(
        &SdfPath::new("/Root_B/PropOrderParent.targetList")?,
        FieldKey::TargetPaths.as_str(),
    )?;
    let Some(Value::PathListOp(rel_op)) = target_paths.as_deref() else {
        panic!("expected PathListOp on targetList");
    };
    let rel_targets: Vec<&str> = rel_op
        .explicit_items()
        .iter()
        .map(SdfPath::as_str)
        .collect();
    assert_eq!(rel_targets, vec!["/Root_B/Target_2", "/Root_B/Target_1"]);

    let conn_paths = reopened.data().try_field(
        &SdfPath::new("/Root_B/PropOrderParent.drivenAttr")?,
        FieldKey::ConnectionPaths.as_str(),
    )?;
    let Some(Value::PathListOp(conn_op)) = conn_paths.as_deref() else {
        panic!("expected PathListOp on drivenAttr");
    };
    let conn_targets: Vec<&str> = conn_op
        .explicit_items()
        .iter()
        .map(SdfPath::as_str)
        .collect();
    assert_eq!(conn_targets, vec!["/Root_B/Src_2.out", "/Root_B/Src_1.out"]);

    // Composition-arc parents and variant body stay completely untouched.
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/RefParent")?,
        vec!["RefChild_Z", "RefChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/PayloadParent")?,
        vec!["PayChild_Z", "PayChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/InheritsParent")?,
        vec!["InhChild_Z", "InhChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/SpecializesParent")?,
        vec!["SpecChild_Z", "SpecChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/VariantParent")?,
        vec!["VarParentChild_Z", "VarParentChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/VariantParent{mode=fast}")?,
        vec!["VarBody_Z", "VarBody_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/Root_B/VariantParent{mode=fast}VarBody_Z")?,
        vec!["Nested_Z", "Nested_A"]
    );

    // Verify expected skip diagnostics were recorded.
    let diag_reason = |parent: &str| {
        report
            .normalization_diagnostics
            .iter()
            .find(|diag| diag.parent_path == parent)
            .map(|diag| diag.reason)
    };
    assert_eq!(
        diag_reason("/"),
        Some(NormalizationSkipReason::ExplicitPrimOrder)
    );
    assert_eq!(
        diag_reason("/Root_B/OrderedParent"),
        Some(NormalizationSkipReason::ExplicitPrimOrder)
    );
    assert_eq!(
        diag_reason("/Root_B/RefParent"),
        Some(NormalizationSkipReason::ParentHasCompositionArcs)
    );
    assert_eq!(
        diag_reason("/Root_B/PayloadParent"),
        Some(NormalizationSkipReason::ParentHasCompositionArcs)
    );
    assert_eq!(
        diag_reason("/Root_B/InheritsParent"),
        Some(NormalizationSkipReason::ParentHasCompositionArcs)
    );
    assert_eq!(
        diag_reason("/Root_B/SpecializesParent"),
        Some(NormalizationSkipReason::ParentHasCompositionArcs)
    );
    assert_eq!(
        diag_reason("/Root_B/VariantParent"),
        Some(NormalizationSkipReason::ParentHasCompositionArcs)
    );
    assert_eq!(
        diag_reason("/Root_B/VariantParent{mode=fast}"),
        Some(NormalizationSkipReason::VariantSpec)
    );
    assert_eq!(
        diag_reason("/Root_B/VariantParent{mode=fast}VarBody_Z"),
        Some(NormalizationSkipReason::VariantSpec)
    );

    // Layer pseudo-root with subLayers and layerRelocates also skips sorting.
    let sub_dir = TempDir::new()?;
    let sub_path = sub_dir.path().join("sub.usda");
    fs::write(&sub_path, "#usda 1.0\ndef Xform \"SubPrim\" {}\n")?;
    let reloc_root = sub_dir.path().join("root.usda");
    fs::write(
        &reloc_root,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    relocates = {
        </Root_B>: </Root_Relocated>
    }
    subLayers = [
        @./sub.usda@
    ]
)

def Xform "Root_B" (
    kind = "component"
)
{
    custom string omni:hoops:metadata:UNIQUE_ID = "sublayer-0001"
}

def Xform "Root_A" {}
"#,
    )?;
    let EnrichmentOutcome::Enriched(sub_report) = enrich_canonical_closure(
        sub_dir.path(),
        &[reloc_root.clone(), sub_path],
        &scope("sublayer-doc"),
        None,
        &registry,
    )?
    else {
        panic!("sublayer root must match revit_hoops_cad");
    };
    let reopened_sub_root = Layer::open(reloc_root.to_str().expect("UTF-8 path"))?;
    assert_eq!(
        read_prim_children(&reopened_sub_root, "/")?,
        vec!["Root_B", "Root_A"]
    );
    assert!(
        sub_report
            .normalization_diagnostics
            .iter()
            .any(|diag| diag.parent_path == "/"
                && diag.reason == NormalizationSkipReason::ParentHasCompositionArcs),
        "layer with subLayers/layerRelocates must record ParentHasCompositionArcs on '/'"
    );
    Ok(())
}

#[test]
fn geometry_uv_transforms_temporal_metadata_schemas_and_exclusions_preserved() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = dir.path().join("rich_semantics.usda");
    fs::write(
        &layer_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "World"
)

def Xform "World" (
    kind = "assembly"
)
{
    def Xform "IdentifiedElement" (
        customData = {
            string vendorTag = "preserve-me"
        }
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "rich-0001"
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            24: (10, 20, 30),
        }
        float3 xformOp:rotateXYZ = (0, 45, 0)
        float3 xformOp:scale = (1, 2, 3)
        uniform token[] xformOpOrder = ["xformOp:translate", "xformOp:rotateXYZ", "xformOp:scale"]
        double animatedHeight.spline = {
            bezier,
            0: 1; post curve (0, 1),
            10: 5; pre (0, 1),
        }

        def Mesh "BodyMesh"
        {
            int[] faceVertexCounts = [3, 4]
            int[] faceVertexIndices = [0, 1, 2, 2, 1, 3, 4]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0), (0, 1, 1)]
            texCoord2f[] primvars:st = [(0, 0), (1, 0), (1, 1), (0, 1), (0.5, 0.5)] (
                interpolation = "vertex"
            )

            def GeomSubset "Subset_B"
            {
                int[] indices = [1]
            }

            def GeomSubset "Subset_A"
            {
                int[] indices = [0]
            }
        }
    }

    def Xform "ApiSchemaContainer" (
        prepend apiSchemas = ["MaterialBindingAPI"]
    )
    {
        def Xform "ApiChild_Z" {}
        def Xform "ApiChild_A" {}
    }

    over "OverParent"
    {
        def Xform "OverChild_Z" {}
        def Xform "OverChild_A" {}
    }

    def Xform "MixedSpecifierParent"
    {
        over "OverSibling_Z" {}
        def Xform "DefSibling_A" {}
    }

    class Xform "AbstractClass"
    {
        def Xform "ClassChild_Z"
        {
            def Xform "Inner_Z" {}
            def Xform "Inner_A" {}
        }
        def Xform "ClassChild_A" {}
    }

    def Scope "Prototypes"
    {
        def Xform "Proto_Z" {}
        def Xform "Proto_A" {}
    }

    def Scope "Looks"
    {
        def Material "Mat_Z" {}
        def Material "Mat_A" {}
    }

    def Scope "Cameras"
    {
        def Camera "Cam_Z" {}
        def Camera "Cam_A" {}
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let EnrichmentOutcome::Enriched(report) = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &scope("rich-semantics-doc"),
        None,
        &registry,
    )?
    else {
        panic!("layer must match revit_hoops_cad");
    };

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 path"))?;

    // Mesh with GeomSubset children stays unsorted (UncertainParentSemantics).
    assert_eq!(
        read_prim_children(&reopened, "/World/IdentifiedElement/BodyMesh")?,
        vec!["Subset_B", "Subset_A"]
    );
    // Parent with apiSchemas stays unsorted (UncertainParentSemantics).
    assert_eq!(
        read_prim_children(&reopened, "/World/ApiSchemaContainer")?,
        vec!["ApiChild_Z", "ApiChild_A"]
    );
    // Non-def parent, non-def child, and class subtree stay untouched.
    assert_eq!(
        read_prim_children(&reopened, "/World/OverParent")?,
        vec!["OverChild_Z", "OverChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/World/MixedSpecifierParent")?,
        vec!["OverSibling_Z", "DefSibling_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/World/AbstractClass")?,
        vec!["ClassChild_Z", "ClassChild_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/World/AbstractClass/ClassChild_Z")?,
        vec!["Inner_Z", "Inner_A"]
    );
    // Excluded subtrees stay untouched.
    assert_eq!(
        read_prim_children(&reopened, "/World/Prototypes")?,
        vec!["Proto_Z", "Proto_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/World/Looks")?,
        vec!["Mat_Z", "Mat_A"]
    );
    assert_eq!(
        read_prim_children(&reopened, "/World/Cameras")?,
        vec!["Cam_Z", "Cam_A"]
    );

    let diag_reason = |parent: &str| {
        report
            .normalization_diagnostics
            .iter()
            .find(|diag| diag.parent_path == parent)
            .map(|diag| diag.reason)
    };
    assert_eq!(
        diag_reason("/World/IdentifiedElement/BodyMesh"),
        Some(NormalizationSkipReason::UncertainParentSemantics)
    );
    assert_eq!(
        diag_reason("/World/ApiSchemaContainer"),
        Some(NormalizationSkipReason::UncertainParentSemantics)
    );
    assert_eq!(
        diag_reason("/World/OverParent"),
        Some(NormalizationSkipReason::NonDefParentSpecifier)
    );
    assert_eq!(
        diag_reason("/World/MixedSpecifierParent"),
        Some(NormalizationSkipReason::NonDefChildSpecifier)
    );
    assert_eq!(
        diag_reason("/World/AbstractClass"),
        Some(NormalizationSkipReason::NonDefParentSpecifier)
    );
    assert_eq!(
        diag_reason("/World/AbstractClass/ClassChild_Z"),
        Some(NormalizationSkipReason::InsideClassSubtree)
    );
    assert_eq!(
        diag_reason("/World/Prototypes"),
        Some(NormalizationSkipReason::ExcludedByProfile)
    );
    assert_eq!(
        diag_reason("/World/Looks"),
        Some(NormalizationSkipReason::ExcludedByProfile)
    );
    assert_eq!(
        diag_reason("/World/Cameras"),
        Some(NormalizationSkipReason::ExcludedByProfile)
    );

    // Confirm xformOpOrder, timeSamples, spline, mesh topology, and UV primvar survived intact.
    assert_eq!(
        reopened
            .data()
            .try_field(
                &SdfPath::new("/World/IdentifiedElement.xformOpOrder")?,
                FieldKey::Default.as_str()
            )?
            .as_deref(),
        Some(&Value::TokenVec(vec![
            openusd::tf::Token::new("xformOp:translate"),
            openusd::tf::Token::new("xformOp:rotateXYZ"),
            openusd::tf::Token::new("xformOp:scale"),
        ]))
    );
    assert!(
        reopened
            .data()
            .try_field(
                &SdfPath::new("/World/IdentifiedElement.xformOp:translate")?,
                FieldKey::TimeSamples.as_str()
            )?
            .is_some()
    );
    assert!(
        reopened
            .data()
            .try_field(
                &SdfPath::new("/World/IdentifiedElement.animatedHeight")?,
                FieldKey::Spline.as_str()
            )?
            .is_some()
    );
    assert_eq!(
        reopened
            .data()
            .try_field(
                &SdfPath::new("/World/IdentifiedElement/BodyMesh.faceVertexIndices")?,
                FieldKey::Default.as_str()
            )?
            .as_deref(),
        Some(&Value::IntVec(vec![0, 1, 2, 2, 1, 3, 4]))
    );
    assert!(
        reopened
            .data()
            .try_field(
                &SdfPath::new("/World/IdentifiedElement/BodyMesh.primvars:st")?,
                FieldKey::Default.as_str()
            )?
            .is_some()
    );
    Ok(())
}

#[test]
fn generic_usd_with_unsorted_siblings_is_never_reordered() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = dir.path().join("generic.usda");
    let raw = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)

def Xform "SceneRoot"
{
    def Xform "Z_Prim" {}
    def Xform "A_Prim" {}
}
"#;
    fs::write(&layer_path, raw)?;
    let bytes_before = fs::read(&layer_path)?;

    let registry = ProfileRegistry::load_builtin()?;
    let outcome = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &scope("generic-doc"),
        Some("usda"),
        &registry,
    )?;

    assert_eq!(outcome, EnrichmentOutcome::GenericUnmatched);
    assert_eq!(
        fs::read(&layer_path)?,
        bytes_before,
        "generic USD must remain byte-identical with zero sibling reordering"
    );
    Ok(())
}

#[test]
fn disabled_sibling_sort_and_recipe_hash_determinism() -> Result<()> {
    let profile_dir = TempDir::new()?;
    let mut profile_json: serde_json::Value = serde_json::from_str(HOOPS_PROFILE_JSON)?;
    profile_json["normalization"]["permit_safe_sibling_sort"] = serde_json::json!(false);
    fs::write(
        profile_dir.path().join("revit_hoops_cad.json"),
        serde_json::to_string_pretty(&profile_json)?,
    )?;
    let disabled_registry = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let enabled_registry = ProfileRegistry::load_builtin()?;

    let source_usda = r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "Z_Wall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "id-z"
    }

    def Xform "A_Wall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "id-a"
    }
}
"#;

    let dir_off = TempDir::new()?;
    let path_off = dir_off.path().join("model.usda");
    fs::write(&path_off, source_usda)?;
    let before_order = read_all_prim_children(&path_off)?;

    let EnrichmentOutcome::Enriched(report_off_1) = enrich_canonical_closure(
        dir_off.path(),
        std::slice::from_ref(&path_off),
        &scope("recipe-doc"),
        None,
        &disabled_registry,
    )?
    else {
        panic!("expected enriched outcome with sorting disabled");
    };
    assert_eq!(report_off_1.enriched_prims.len(), 2);
    assert!(report_off_1.normalized_parents.is_empty());
    assert_eq!(read_all_prim_children(&path_off)?, before_order);
    assert!(report_off_1.normalization_diagnostics.iter().any(
        |d| d.parent_path == "/Root" && d.reason == NormalizationSkipReason::DisabledByProfile
    ));

    let EnrichmentOutcome::Enriched(report_off_2) = enrich_canonical_closure(
        dir_off.path(),
        std::slice::from_ref(&path_off),
        &scope("recipe-doc"),
        None,
        &disabled_registry,
    )?
    else {
        panic!("expected idempotent enriched outcome");
    };
    assert_eq!(
        report_off_1.normalization_recipe_hash,
        report_off_2.normalization_recipe_hash
    );

    let dir_on = TempDir::new()?;
    let path_on = dir_on.path().join("model.usda");
    fs::write(&path_on, source_usda)?;
    let EnrichmentOutcome::Enriched(report_on) = enrich_canonical_closure(
        dir_on.path(),
        std::slice::from_ref(&path_on),
        &scope("recipe-doc"),
        None,
        &enabled_registry,
    )?
    else {
        panic!("expected enriched outcome with sorting enabled");
    };
    assert_eq!(report_on.normalized_parents.len(), 1);
    assert_ne!(
        report_off_1.normalization_recipe_hash,
        report_on.normalization_recipe_hash
    );
    Ok(())
}

#[test]
fn normalization_is_idempotent_and_text_writer_reexport_is_byte_identical() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = dir.path().join("model.usda");
    fs::write(
        &layer_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "Z_Wall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "idem-0002"
    }

    def Xform "A_Wall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "idem-0001"
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let doc_scope = scope("idem-doc");

    let EnrichmentOutcome::Enriched(first) = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &doc_scope,
        None,
        &registry,
    )?
    else {
        panic!("first run must enrich");
    };
    assert_eq!(first.normalized_parents.len(), 1);
    let first_bytes = fs::read(&layer_path)?;

    let EnrichmentOutcome::Enriched(second) = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &doc_scope,
        None,
        &registry,
    )?
    else {
        panic!("second run must succeed idempotently");
    };
    assert!(second.normalized_parents.is_empty());
    assert_eq!(second.already_enriched_count, 2);
    assert_eq!(
        first.normalization_recipe_hash,
        second.normalization_recipe_hash
    );
    assert_eq!(fs::read(&layer_path)?, first_bytes);

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 path"))?;
    let writer_text = TextWriter::write_to_string(reopened.data())?;
    assert_eq!(
        writer_text.as_bytes(),
        first_bytes.as_slice(),
        "TextWriter re-export of canonicalized layer must be byte-identical"
    );
    Ok(())
}

#[test]
fn corrupt_prim_children_on_disk_fails_closed_without_mutating_file() -> Result<()> {
    let registry = ProfileRegistry::load_builtin()?;

    // Case 1: duplicate sibling prim declarations produce duplicate primChildren tokens.
    let dir_dup = TempDir::new()?;
    let dup_layer = dir_dup.path().join("duplicate_sibling.usda");
    fs::write(
        &dup_layer,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "DupChild" {}
    def Xform "DupChild" {}
}
"#,
    )?;
    let dup_before = fs::read(&dup_layer)?;
    let dup_err = enrich_canonical_closure(
        dir_dup.path(),
        std::slice::from_ref(&dup_layer),
        &scope("dup-prim-children-doc"),
        None,
        &registry,
    )
    .expect_err("duplicate sibling prim names must fail closed");
    assert!(
        matches!(
            dup_err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, .. } if parent_path == "/Root"
        ),
        "unexpected error: {dup_err:?}"
    );
    assert_eq!(fs::read(&dup_layer)?, dup_before);

    // Case 2: non-TokenVec primChildren metadata fails closed without touching disk.
    let dir_bad = TempDir::new()?;
    let bad_layer = dir_bad.path().join("bad_prim_children.usda");
    fs::write(
        &bad_layer,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    primChildren = "corrupt"
)
{
}
"#,
    )?;
    let bad_before = fs::read(&bad_layer)?;
    let bad_err = enrich_canonical_closure(
        dir_bad.path(),
        std::slice::from_ref(&bad_layer),
        &scope("bad-prim-children-doc"),
        None,
        &registry,
    )
    .expect_err("non-TokenVec primChildren must fail closed");
    assert!(
        matches!(
            bad_err,
            EnrichmentError::InvalidLayerStructure { ref parent_path, .. } if parent_path == "/Root"
        ),
        "unexpected error: {bad_err:?}"
    );
    assert_eq!(fs::read(&bad_layer)?, bad_before);
    Ok(())
}

#[test]
fn multi_layer_owned_closure_normalizes_deterministically_and_rejects_external_layer() -> Result<()>
{
    let dir = TempDir::new()?;
    let root_layer = dir.path().join("root.usda");
    let child_b = dir.path().join("z_part.usda");
    let child_a = dir.path().join("a_part.usda");

    fs::write(
        &root_layer,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "PartZ" (
        prepend references = @./z_part.usda@</PartZ>
    ) {}
    def Xform "PartA" (
        prepend references = @./a_part.usda@</PartA>
    ) {}
}
"#,
    )?;

    fs::write(
        &child_b,
        r#"#usda 1.0
(
    defaultPrim = "PartZ"
)

def Xform "PartZ"
{
    def Xform "Z2" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "multi-z2"
    }
    def Xform "Z1" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "multi-z1"
    }
}
"#,
    )?;

    fs::write(
        &child_a,
        r#"#usda 1.0
(
    defaultPrim = "PartA"
)

def Xform "PartA"
{
    def Xform "A2" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "multi-a2"
    }
    def Xform "A1" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "multi-a1"
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;

    // Supply non-root layers in reverse order to prove root-first + POSIX-sorted determinism.
    let EnrichmentOutcome::Enriched(report) = enrich_canonical_closure(
        dir.path(),
        &[root_layer.clone(), child_b.clone(), child_a.clone()],
        &scope("multi-layer-doc"),
        None,
        &registry,
    )?
    else {
        panic!("multi-layer owned closure must match revit_hoops_cad");
    };

    let normalized_layers: Vec<&str> = report
        .normalized_parents
        .iter()
        .map(|rec| rec.layer.as_str())
        .collect();
    assert_eq!(
        normalized_layers,
        vec!["root.usda", "a_part.usda", "z_part.usda"]
    );

    assert_eq!(
        read_prim_children(&Layer::open(root_layer.to_str().expect("UTF-8"))?, "/Root")?,
        vec!["PartA", "PartZ"]
    );
    assert_eq!(
        read_prim_children(&Layer::open(child_a.to_str().expect("UTF-8"))?, "/PartA")?,
        vec!["A1", "A2"]
    );
    assert_eq!(
        read_prim_children(&Layer::open(child_b.to_str().expect("UTF-8"))?, "/PartZ")?,
        vec!["Z1", "Z2"]
    );

    // External layer outside owned_root must fail closed with zero disk writes.
    let outside = TempDir::new()?;
    let outside_layer = outside.path().join("external.usda");
    fs::write(&outside_layer, "#usda 1.0\ndef Xform \"Ext\" {}\n")?;
    let outside_before = fs::read(&outside_layer)?;
    let err = enrich_canonical_closure(
        dir.path(),
        &[root_layer, outside_layer.clone()],
        &scope("multi-layer-doc"),
        None,
        &registry,
    )
    .expect_err("external non-owned layer must fail closed");
    assert!(matches!(err, EnrichmentError::NonOwnedLayer { .. }));
    assert_eq!(fs::read(&outside_layer)?, outside_before);
    Ok(())
}

#[test]
fn short_property_and_prim_order_opinions_fail_closed_on_edited_layers_and_pass_when_unedited()
-> Result<()> {
    let registry = ProfileRegistry::load_builtin()?;

    // Case 1: 1-element PropertyOrder on an edited layer must fail closed and restore pre-edit bytes.
    let dir_prop_one = TempDir::new()?;
    let prop_one_path = dir_prop_one.path().join("prop_order_one.usda");
    fs::write(
        &prop_one_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "PropOrdered"
    {
        reorder properties = ["propZ"]
        custom string propA = "a"
        custom string propZ = "z"
    }

    def Xform "IdentifiedWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "short-prop-1"
    }
}
"#,
    )?;
    let prop_one_before = fs::read(&prop_one_path)?;
    let err = enrich_canonical_closure(
        dir_prop_one.path(),
        std::slice::from_ref(&prop_one_path),
        &scope("short-prop-one-doc"),
        None,
        &registry,
    )
    .expect_err("edited layer with 1-element propertyOrder must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref layer, ref reason }
                if layer == "prop_order_one.usda" && reason.contains("propertyOrder")
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&prop_one_path)?, prop_one_before);

    // Case 2: empty PropertyOrder (`[]`) on an edited layer must fail closed and restore pre-edit bytes.
    let dir_prop_empty = TempDir::new()?;
    let prop_empty_path = dir_prop_empty.path().join("prop_order_empty.usda");
    fs::write(
        &prop_empty_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "PropOrdered"
    {
        reorder properties = []
        custom string propA = "a"
    }

    def Xform "IdentifiedWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "short-prop-empty"
    }
}
"#,
    )?;
    let prop_empty_before = fs::read(&prop_empty_path)?;
    let err = enrich_canonical_closure(
        dir_prop_empty.path(),
        std::slice::from_ref(&prop_empty_path),
        &scope("short-prop-empty-doc"),
        None,
        &registry,
    )
    .expect_err("edited layer with empty propertyOrder must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref layer, ref reason }
                if layer == "prop_order_empty.usda" && reason.contains("propertyOrder")
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&prop_empty_path)?, prop_empty_before);

    // Case 3: 1-element nameChildren PrimOrder on an edited layer must fail closed so Run 1
    // cannot strip PrimOrder and cause Run 2 to sort and drift.
    let dir_name_children = TempDir::new()?;
    let name_children_path = dir_name_children.path().join("prim_order_child.usda");
    fs::write(
        &name_children_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "OrderedParent"
    {
        reorder nameChildren = ["Child_Z"]

        def Xform "Child_Z" {}
        def Xform "Child_A" {}
    }

    def Xform "IdentifiedWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "short-prim-child"
    }
}
"#,
    )?;
    let name_children_before = fs::read(&name_children_path)?;
    let err = enrich_canonical_closure(
        dir_name_children.path(),
        std::slice::from_ref(&name_children_path),
        &scope("short-prim-child-doc"),
        None,
        &registry,
    )
    .expect_err("edited layer with 1-element nameChildren primOrder must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref layer, ref reason }
                if layer == "prim_order_child.usda" && reason.contains("primOrder")
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&name_children_path)?, name_children_before);

    // Case 4: 1-element rootPrims PrimOrder on an edited layer must fail closed and roll back.
    let dir_root_prims = TempDir::new()?;
    let root_prims_path = dir_root_prims.path().join("prim_order_root.usda");
    fs::write(
        &root_prims_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root_B"
)

reorder rootPrims = ["Root_B"]

def Xform "Root_B"
{
    def Xform "IdentifiedWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "short-prim-root"
    }
}

def Xform "Root_A" {}
"#,
    )?;
    let root_prims_before = fs::read(&root_prims_path)?;
    let err = enrich_canonical_closure(
        dir_root_prims.path(),
        std::slice::from_ref(&root_prims_path),
        &scope("short-prim-root-doc"),
        None,
        &registry,
    )
    .expect_err("edited layer with 1-element rootPrims primOrder must fail closed");
    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref layer, ref reason }
                if layer == "prim_order_root.usda" && reason.contains("primOrder")
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&root_prims_path)?, root_prims_before);

    // Case 5: Already-canonical unedited layer with 1-element PropertyOrder succeeds cleanly
    // without touching disk and preserves the authored opinion verbatim.
    let dir_unedited = TempDir::new()?;
    let unedited_path = dir_unedited.path().join("unedited_short_prop.usda");
    fs::write(
        &unedited_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "IdentifiedWall" (
        customData = {
            dictionary nemeton = {
                string id = "unedited-prop-1"
                string role = "instance"
                string source = "revit"
            }
        }
        kind = "component"
    )
    {
        reorder properties = ["propZ"]
        custom string omni:hoops:metadata:UNIQUE_ID = "unedited-prop-1"
        custom string propA = "a"
        custom string propZ = "z"
    }
}
"#,
    )?;
    let unedited_before = fs::read(&unedited_path)?;
    let EnrichmentOutcome::Enriched(report) = enrich_canonical_closure(
        dir_unedited.path(),
        std::slice::from_ref(&unedited_path),
        &scope("unedited-short-prop-doc"),
        None,
        &registry,
    )?
    else {
        panic!("already-canonical unedited layer must succeed");
    };
    assert_eq!(report.already_enriched_count, 1);
    assert!(report.normalized_parents.is_empty());
    assert_eq!(fs::read(&unedited_path)?, unedited_before);
    let reopened = Layer::open(unedited_path.to_str().expect("UTF-8 path"))?;
    assert_eq!(
        read_token_vec_field(&reopened, "/Root/IdentifiedWall", FieldKey::PropertyOrder)?,
        vec!["propZ"]
    );
    Ok(())
}

#[test]
fn failed_round_trip_rolls_back_all_exported_layers_to_exact_pre_edit_bytes() -> Result<()> {
    let dir = TempDir::new()?;
    let root_layer = dir.path().join("root.usda");
    let part_layer = dir.path().join("part.usda");

    // Layer 0 (`root.usda`) has unsorted eligible siblings and exports cleanly FIRST.
    fs::write(
        &root_layer,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "PartZ" (
        prepend references = @./part.usda@</PartZ>
    ) {}
    def Xform "PartA" {}
}
"#,
    )?;

    // Layer 1 (`part.usda`) needs enrichment AND authors a 1-element PropertyOrder that
    // TextWriter drops on export, triggering post-export RoundTripVerification failure.
    fs::write(
        &part_layer,
        r#"#usda 1.0
(
    defaultPrim = "PartZ"
)

def Xform "PartZ"
{
    def Xform "IdentifiedPart" (
        kind = "component"
    )
    {
        reorder properties = ["propZ"]
        custom string omni:hoops:metadata:UNIQUE_ID = "rollback-part-1"
        custom string propA = "a"
        custom string propZ = "z"
    }
}
"#,
    )?;

    let root_before = fs::read(&root_layer)?;
    let part_before = fs::read(&part_layer)?;

    let registry = ProfileRegistry::load_builtin()?;
    let err = enrich_canonical_closure(
        dir.path(),
        &[root_layer.clone(), part_layer.clone()],
        &scope("rollback-multi-layer-doc"),
        None,
        &registry,
    )
    .expect_err("post-export round-trip failure on layer 1 must fail closed");

    assert!(
        matches!(
            err,
            EnrichmentError::RoundTripVerification { ref layer, ref reason }
                if layer == "part.usda" && reason.contains("propertyOrder")
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read(&root_layer)?,
        root_before,
        "already-exported layer 0 (root.usda) must be restored byte-for-byte on rollback"
    );
    assert_eq!(
        fs::read(&part_layer)?,
        part_before,
        "failing layer 1 (part.usda) must be restored byte-for-byte on rollback"
    );
    Ok(())
}
