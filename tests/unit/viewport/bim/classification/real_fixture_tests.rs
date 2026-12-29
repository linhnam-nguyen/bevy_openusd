use openusd::usd::Stage;
use usd_model::{CanonicalValue, SnapshotSource};
use usd_semantic::{SemanticConfig, SemanticExtractor};
use viewport_protocol::{BimFieldKey, ClassificationLevel, ClassificationRecipe};

use super::BimReadService;

#[test]
#[ignore = "requires the supplied external NVIDIA/Revit Connector export"]
fn real_nvidia_fixture_projects_element_only_leaf_when_family_is_unvalidated() -> anyhow::Result<()>
{
    let fixture = usd_support::resolve_external_asset_path("Omniverse/V2/Projet1.usdc");
    let stage = Stage::open(fixture.to_str().expect("fixture path is valid UTF-8"))?;
    let config = SemanticConfig::for_nvidia_revit_connector();
    let snapshot = SemanticExtractor::new(config).extract(
        &stage,
        SnapshotSource::Working {
            session: "real-nvidia-fixture".to_owned(),
            live_revision: 1,
        },
    )?;
    let wall = snapshot
        .entities
        .values()
        .find(|entity| {
            entity.properties.iter().any(|property| {
                property.name == "BIM:Instance:ElementId"
                    && property.value == CanonicalValue::Text("150663".to_owned())
            })
        })
        .expect("real Revit wall entity");
    assert_eq!(wall.semantic.bim.element_id.as_deref(), Some("150663"));
    assert_eq!(wall.semantic.bim.family_name, None);
    assert_eq!(
        wall.semantic.bim_classification.category.as_deref(),
        Some("Murs")
    );
    assert_eq!(
        wall.semantic.bim_classification.type_name.as_deref(),
        Some("Générique - 200 mm")
    );
    assert_eq!(
        wall.semantic
            .bim_classification
            .category_property
            .as_deref(),
        Some("BIM:Instance:Category")
    );
    assert_eq!(
        wall.semantic
            .bim_classification
            .type_name_property
            .as_deref(),
        Some("BIM:Type:Name")
    );
    assert!(wall.properties.iter().any(|property| {
        property.name == "BIM:Type:Name"
            && property.value == CanonicalValue::Text("Générique - 200 mm".to_owned())
    }));

    let mut service = BimReadService::new(&snapshot);
    let recipe = ClassificationRecipe::new(vec![ClassificationLevel::new(
        "category-property",
        BimFieldKey::Category,
    )]);
    let roots = service
        .classification_page(&recipe, None, 0, 20)
        .expect("real category roots");
    let murs = roots
        .nodes
        .iter()
        .find(|node| node.name == "Murs")
        .map(|node| node.id.clone())
        .expect("real wall category group");
    let leaves = service
        .classification_page(&recipe, Some(&murs), 0, 20)
        .expect("real wall leaves");
    let wall_leaf = leaves
        .nodes
        .iter()
        .find(|node| {
            node.anchor
                .as_ref()
                .is_some_and(|anchor| anchor.prim_path == wall.prim_path)
        })
        .expect("real wall classification leaf");
    assert_eq!(wall_leaf.name, "150663");
    assert!(!wall_leaf.name.contains("Murs"));
    Ok(())
}

#[test]
fn real_testspaces_noria_catalogue_and_projet1_verbatim_values_if_present() -> anyhow::Result<()> {
    let noria_path = std::path::Path::new(r"D:\Nemeton\TestSpaces\TestUSDs\NORIA_900.usdz");
    if noria_path.exists() {
        let stage = Stage::open(noria_path.to_str().expect("valid UTF-8 path"))?;
        let snapshot = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
            .extract(
                &stage,
                SnapshotSource::Working {
                    session: "real-noria-catalogue".to_owned(),
                    live_revision: 1,
                },
            )?;
        let index = super::BimReadIndex::build(&snapshot);
        assert!(
            !index.entity_order().is_empty(),
            "NORIA_900 must yield BIM entities in BimReadIndex"
        );
        let catalogue = index.field_catalogue(1);
        assert!(
            catalogue
                .fields
                .iter()
                .any(|field| field.key == BimFieldKey::Category),
            "NORIA_900 field catalogue must expose Category"
        );
        assert!(
            catalogue
                .fields
                .iter()
                .any(|field| field.key == BimFieldKey::Family),
            "NORIA_900 field catalogue must expose Family"
        );
        assert!(
            catalogue
                .fields
                .iter()
                .any(|field| field.key == BimFieldKey::Type),
            "NORIA_900 field catalogue must expose Type"
        );
        let level_field = catalogue
            .fields
            .iter()
            .find(|field| {
                matches!(
                    &field.key,
                    BimFieldKey::Property(name) if name == "omni:hoops:metadata:Constraints:Level"
                )
            })
            .expect("NORIA_900 field catalogue must expose Constraints:Level");
        assert_eq!(level_field.label, "Level");
        assert_eq!(level_field.group.as_deref(), Some("Constraints"));
        assert!(
            !catalogue.fields.iter().any(|field| matches!(
                &field.key,
                BimFieldKey::Property(name) if name == "omni:hoops:metadata:Other:Category"
            )),
            "normalized Category property should be deduplicated from raw catalogue fields"
        );
    }

    let projet1_path = std::path::Path::new(r"D:\Nemeton\TestSpaces\TestUSDs\Projet1\Projet1.usdc");
    if projet1_path.exists() {
        let stage = Stage::open(projet1_path.to_str().expect("valid UTF-8 path"))?;
        let snapshot = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
            .extract(
                &stage,
                SnapshotSource::Working {
                    session: "real-projet1-verbatim".to_owned(),
                    live_revision: 1,
                },
            )?;
        let windows = snapshot
            .entities
            .values()
            .filter(|entity| {
                entity.semantic.bim_classification.category.as_deref() == Some("Fenêtres")
            })
            .collect::<Vec<_>>();
        assert!(
            !windows.is_empty(),
            "Projet1 must contain Fenêtres entities"
        );
        let has_verbatim_niveau = windows.iter().any(|entity| {
            entity.properties.iter().any(|property| {
                property.name == "BIM:Instance:Niveau"
                    && property.value == CanonicalValue::Text("0406 x 0610mm".to_owned())
            })
        });
        assert!(
            has_verbatim_niveau,
            "Projet1 window authored BIM:Instance:Niveau value must be preserved verbatim"
        );
    }
    Ok(())
}
