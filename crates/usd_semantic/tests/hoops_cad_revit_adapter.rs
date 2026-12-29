//! Integration tests for HOOPS CAD Revit recognition, prim display-name
//! fallback precedence, and real-fixture empirical validation.

use std::path::Path;

use anyhow::Result;
use openusd::usd::Stage;
use usd_model::SnapshotSource;
use usd_semantic::{SemanticConfig, SemanticExtractor};

fn working_source(session: &str) -> SnapshotSource {
    SnapshotSource::Working {
        session: session.to_owned(),
        live_revision: 1,
    }
}

#[test]
fn runtime_revit_adapter_recognizes_hoops_cad_revit_entities_and_excludes_non_bim_prims()
-> Result<()> {
    let fixture = usd_support::resolve_crate_fixture_path(
        env!("CARGO_MANIFEST_DIR"),
        "source_export_audit/revit_hoops_cad_sample.usda",
    );
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(fixture.to_str().expect("fixture path is UTF-8"))?;

    let snapshot = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
        .extract(&stage, working_source("hoops-cad-sample"))?;

    let wall = snapshot
        .entities
        .values()
        .find(|entity| entity.prim_path.ends_with("/Wall_Ext_200mm_1"))
        .expect("HOOPS wall prim exists");
    assert!(
        wall.semantic.is_bim_entity(),
        "HOOPS CAD Revit element with UNIQUE_ID must be recognized as a BIM entity"
    );
    assert_eq!(
        wall.semantic.bim.element_id.as_deref(),
        Some("11111111-1111-4111-8111-111111111111-00010001")
    );
    assert_eq!(
        wall.semantic.bim_classification.category.as_deref(),
        Some("Walls")
    );
    assert_eq!(
        wall.semantic.bim_classification.family_name.as_deref(),
        Some("Basic Wall")
    );
    assert_eq!(
        wall.semantic.bim_classification.type_name.as_deref(),
        Some("Exterior 200mm")
    );
    assert_eq!(
        wall.semantic
            .bim_classification
            .category_property
            .as_deref(),
        Some("omni:hoops:metadata:Other:Category")
    );
    assert_eq!(
        wall.semantic
            .bim_classification
            .family_name_property
            .as_deref(),
        Some("omni:hoops:metadata:Other:tn__FamilyName_mA")
    );
    assert_eq!(
        wall.semantic
            .bim_classification
            .type_name_property
            .as_deref(),
        Some("omni:hoops:metadata:tn__IdentityData_qC:tn__TypeName_i8")
    );

    // Child Mesh and non-BIM containers must remain excluded from BIM entities.
    let wall_mesh = snapshot
        .entities
        .values()
        .find(|entity| entity.prim_path.ends_with("/Wall_Ext_200mm_1/Mesh"))
        .expect("child Mesh prim exists");
    assert!(
        !wall_mesh.semantic.is_bim_entity(),
        "child Mesh prim must not be promoted to a BIM entity"
    );

    let site_root = snapshot
        .entities
        .values()
        .find(|entity| entity.prim_path.ends_with("/SiteRoot"))
        .expect("SiteRoot prim exists");
    assert!(
        !site_root.semantic.is_bim_entity(),
        "container prim without UNIQUE_ID must not be promoted to a BIM entity"
    );

    Ok(())
}

#[test]
fn semantic_extraction_resolves_standard_display_name_and_ui_hints_with_utf8() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let usda_path = dir.path().join("display_name_precedence.usda");
    std::fs::write(
        &usda_path,
        r#"#usda 1.0
def Xform "Root" {
    def Xform "tn__AttrWins_01" (
        displayName = "Standard Name"
        uiHints = {
            string displayName = "Hints Name"
        }
    ) {
        token ui:displayName = "Attribute Name"
    }
    def Xform "tn__LegacyWins_02" (
        ui:displayName = "Legacy Meta Name"
        displayName = "Standard Name"
    ) {}
    def Xform "tn__StandardWins_03" (
        displayName = "XFS0_BW1_MEC_détaché"
        uiHints = {
            string displayName = "Hints Fallback"
        }
    ) {}
    def Xform "tn__UiHintsOnly_04" (
        uiHints = {
            string displayName = "Niveau étage 1"
        }
    ) {}
    def Xform "RawNameFallback_05" {}
}
"#,
    )?;
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(usda_path.to_str().expect("temp path is UTF-8"))?;

    let snapshot = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
        .extract(&stage, working_source("display-name-precedence"))?;
    let by_path = |suffix: &str| {
        snapshot
            .entities
            .values()
            .find(|entity| entity.prim_path == suffix)
            .expect("prim present")
            .semantic
            .display_name
            .as_deref()
    };

    assert_eq!(by_path("/Root/tn__AttrWins_01"), Some("Attribute Name"));
    assert_eq!(by_path("/Root/tn__LegacyWins_02"), Some("Legacy Meta Name"));
    assert_eq!(
        by_path("/Root/tn__StandardWins_03"),
        Some("XFS0_BW1_MEC_détaché")
    );
    assert_eq!(by_path("/Root/tn__UiHintsOnly_04"), Some("Niveau étage 1"));
    assert_eq!(by_path("/Root/RawNameFallback_05"), None);
    Ok(())
}

#[test]
fn hoops_fallback_matches_by_display_name_when_encoded_tokens_vary_and_skips_empty_duplicates()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let usda_path = dir.path().join("hoops_display_name_fallback.usda");
    std::fs::write(
        &usda_path,
        r#"#usda 1.0
def Xform "Root" {
    def Xform "CustomEncodedElement" (
        displayName = "Pump P-101"
    ) {
        custom string omni:hoops:metadata:UNIQUE_ID = "22222222-2222-4222-8222-222222222222-00020002"
        custom string omni:hoops:metadata:Other:custom_cat_v2 = "Mechanical Equipment" (
            displayName = "omni:hoops:metadata:Other:Category"
        )
        custom string omni:hoops:metadata:Other:aaa_empty_family = "   " (
            displayName = "omni:hoops:metadata:Other:Family Name"
        )
        custom string omni:hoops:metadata:Other:zzz_real_family = "Centrifugal Pump" (
            displayName = "omni:hoops:metadata:Other:Family Name"
        )
        custom string omni:hoops:metadata:Identity:custom_type_v2 = "Model 500" (
            displayName = "omni:hoops:metadata:Identity Data:Type Name"
        )
    }
}
"#,
    )?;
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(usda_path.to_str().expect("temp path is UTF-8"))?;

    let snapshot = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
        .extract(&stage, working_source("hoops-display-name-fallback"))?;
    let pump = snapshot
        .entities
        .values()
        .find(|entity| entity.prim_path == "/Root/CustomEncodedElement")
        .expect("custom-encoded HOOPS element exists");

    assert!(pump.semantic.is_bim_entity());
    assert_eq!(
        pump.semantic.bim_classification.category.as_deref(),
        Some("Mechanical Equipment")
    );
    assert_eq!(
        pump.semantic.bim_classification.family_name.as_deref(),
        Some("Centrifugal Pump")
    );
    assert_eq!(
        pump.semantic.bim_classification.type_name.as_deref(),
        Some("Model 500")
    );
    assert_eq!(
        pump.semantic
            .bim_classification
            .family_name_property
            .as_deref(),
        Some("omni:hoops:metadata:Other:zzz_real_family")
    );
    assert_eq!(
        pump.semantic
            .bim_classification
            .type_name_property
            .as_deref(),
        Some("omni:hoops:metadata:Identity:custom_type_v2")
    );
    Ok(())
}

#[test]
fn real_testspaces_models_verify_bim_entities_and_mesh_parent_ancestry_if_present() -> Result<()> {
    let models = [
        (
            "Projet1",
            r"D:\Nemeton\TestSpaces\TestUSDs\Projet1\Projet1.usdc",
        ),
        (
            "NORIA_900",
            r"D:\Nemeton\TestSpaces\TestUSDs\NORIA_900.usdz",
        ),
        (
            "MEC",
            r"D:\Nemeton\TestSpaces\A\P1\models\XFS0_BW1_MEC_détaché\model.usda",
        ),
    ];

    for (label, raw_path) in models {
        let path = Path::new(raw_path);
        if !path.is_file() {
            continue;
        }
        let stage = Stage::builder()
            .schema_registry(openusd_schemas::schema_registry())
            .open(raw_path)?;
        let snapshot = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
            .extract(&stage, working_source(label))?;

        let bim_entities = snapshot
            .entities
            .values()
            .filter(|entity| entity.semantic.is_bim_entity())
            .count();
        assert!(
            bim_entities > 0,
            "{label} must yield at least one BIM entity, got 0"
        );

        let by_path: std::collections::HashMap<&str, &usd_model::EntitySnapshot> = snapshot
            .entities
            .values()
            .map(|entity| (entity.prim_path.as_str(), entity))
            .collect();
        let mut mesh_total = 0usize;
        let mut mesh_self_bim = 0usize;
        let mut mesh_with_bim_ancestor = 0usize;
        let mut mesh_material_only_with_bim_ancestor = 0usize;
        for entity in snapshot.entities.values() {
            if entity.semantic.type_name.as_deref() != Some("Mesh") {
                continue;
            }
            mesh_total += 1;
            if entity.semantic.is_bim_entity() {
                mesh_self_bim += 1;
                continue;
            }
            let mut cursor = entity.prim_path.as_str();
            let mut has_bim_ancestor = false;
            while let Some((parent, _)) = cursor.rsplit_once('/') {
                if parent.is_empty() {
                    break;
                }
                if by_path
                    .get(parent)
                    .is_some_and(|ancestor| ancestor.semantic.is_bim_entity())
                {
                    has_bim_ancestor = true;
                    break;
                }
                cursor = parent;
            }
            if has_bim_ancestor {
                mesh_with_bim_ancestor += 1;
                if entity
                    .properties
                    .iter()
                    .all(|prop| prop.name.starts_with("omni:hoops:material:"))
                {
                    mesh_material_only_with_bim_ancestor += 1;
                }
            }
        }
        eprintln!(
            "EMPIRICAL[{label}]: total_entities={} bim_entities={} mesh_total={} mesh_self_bim={} mesh_with_bim_ancestor={} mesh_material_only_with_bim_ancestor={}",
            snapshot.entities.len(),
            bim_entities,
            mesh_total,
            mesh_self_bim,
            mesh_with_bim_ancestor,
            mesh_material_only_with_bim_ancestor
        );
    }
    Ok(())
}
