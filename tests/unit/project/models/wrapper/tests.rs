use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use openusd::usd::Stage;
use tempfile::tempdir;
use usd_project::{
    ProjectId, ProjectManifestV1, ProjectRoot, SceneMember, SceneMemberId, SceneMemberTarget,
};

use super::*;
use crate::project::{
    catalog::manifest_store::ManifestStore,
    models::import::{ModelImportRequest, ModelImporter, UsdModelImporter},
};

fn publish_wrapper_for_test(request: ModelWrapperRequest<'_>) -> Result<PublishedModel> {
    let outcome =
        publish_model_wrapper_with_provenance(request, None).map_err(|failure| failure.error)?;
    anyhow::ensure!(
        outcome.cleanup == TransactionCleanup::Complete,
        "Model published but transaction cleanup remained pending"
    );
    Ok(outcome.published)
}

fn source(directory: &Path, name: &str) -> PathBuf {
    let path = directory.join(name);
    fs::write(
        &path,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" (
    kind = "component"
) {
    def Xform "OpaqueChild" {}
}
"#,
    )
    .unwrap();
    path
}

#[test]
fn stable_wrapper_survives_original_source_rename() -> Result<()> {
    let project = tempdir()?;
    let original = source(project.path(), "original.usda");
    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Model Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original.clone(),
        inspection,
    })?;
    let model_id = prepared.id;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    fs::rename(&original, project.path().join("renamed-original.usda"))?;
    assert_eq!(published.id, model_id);
    assert_eq!(published.manifest.models[0].id, model_id);
    assert_eq!(
        published.manifest.models[0].storage_key.as_str(),
        "original"
    );
    let wrapper_path = model_wrapper_path(project.path(), published.id);
    assert!(wrapper_path.exists());
    let wrapper = Stage::open(&wrapper_path.to_string_lossy())?;
    assert!(wrapper.prim("/ModelRoot/Source")?.is_defined()?);
    assert!(
        project
            .path()
            .join("imports/models")
            .join(model_id.to_string())
            .join("model.usda")
            .exists()
    );
    Ok(())
}

#[test]
fn repeated_scene_placements_share_model_id_but_not_member_id() -> Result<()> {
    let model_id = usd_project::ModelId::new_v4();
    let first_model = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(model_id),
        name: None,
        transform: Default::default(),
    };
    let second_model = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(model_id),
        name: None,
        transform: Default::default(),
    };
    assert_ne!(first_model.id, second_model.id);
    assert_eq!(first_model.target, second_model.target);
    Ok(())
}

#[test]
fn composed_model_source_remains_one_opaque_product_model() -> Result<()> {
    let project = tempdir()?;
    let original = source(project.path(), "opaque.usda");
    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Opaque Model Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    assert_eq!(published.manifest.models.len(), 1);
    assert_eq!(published.manifest.root, ProjectRoot::Model(prepared.id));
    assert_eq!(published.manifest.models[0].id, prepared.id);
    assert_eq!(published.manifest.models[0].storage_key.as_str(), "opaque");
    Ok(())
}

#[test]
fn multi_root_source_without_default_prim_can_be_wrapped_as_one_model() -> Result<()> {
    let project = tempdir()?;
    let original = project.path().join("multi-root.usda");
    fs::write(
        &original,
        "#usda 1.0\ndef Xform \"First\" {}\ndef Xform \"Second\" {}\n",
    )?;
    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Multi Root Model Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    let wrapper_path = model_wrapper_path(project.path(), published.id);
    let stage = Stage::open(&wrapper_path.to_string_lossy())?;
    assert!(stage.prim("/ModelRoot/Source/Root_0")?.is_defined()?);
    assert!(stage.prim("/ModelRoot/Source/Root_1")?.is_defined()?);
    Ok(())
}

#[test]
fn packaged_instance_source_can_be_wrapped_as_one_model() -> Result<()> {
    let project = tempdir()?;
    let original = usd_support::resolve_asset_path("external/PointInstancedMedCity.usdz");
    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Packaged Model Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original,
        inspection,
    })?;

    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;
    assert!(model_wrapper_path(project.path(), published.id).is_file());
    Ok(())
}

#[test]
fn skel_root_model_wrapper_preserves_type_name_standalone_and_placed() -> Result<()> {
    let project = tempdir()?;
    let original = project.path().join("bird-model.usda");
    fs::write(
        &original,
        r#"#usda 1.0
(
    defaultPrim = "Bird"
)
def SkelRoot "Bird" (
    kind = "component"
) {
    def Skeleton "Skel" {}
    def Mesh "Body" {}
}
"#,
    )?;
    let parent_id = SceneId::new_v4();
    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "SkelRoot Model Project",
        ProjectRoot::Scene(parent_id),
        vec![usd_project::SceneManifestEntry {
            id: parent_id,
            storage_key: StorageKey::new(parent_id.to_string())?,
            display_name: "Parent".to_owned(),
        }],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    scene_authoring::author_scene_atomic(project.path(), parent_id)?;
    let importer = UsdModelImporter;
    let inspection = importer.inspect(&original)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: original,
        inspection,
    })?;

    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: false,
        placement: Some(ModelPlacement {
            parent_scene_id: parent_id,
            parent_members: &[],
            transform: ScenePlacementTransform::IDENTITY,
        }),
    })?;
    let placement = published
        .placement
        .expect("placed SkelRoot model should return a parent placement");

    let wrapper_path = model_wrapper_path(project.path(), published.id);
    let wrapper_stage = Stage::open(&wrapper_path.to_string_lossy())?;
    assert_eq!(
        wrapper_stage
            .prim("/ModelRoot/Source")?
            .type_name()?
            .as_deref(),
        Some("SkelRoot")
    );

    let parent_path = scene_authoring::scene_path(project.path(), parent_id);
    let parent_stage = Stage::open(&parent_path.to_string_lossy())?;
    let member_source_path = format!(
        "{}/Source",
        scene_authoring::scene_member_path(placement.id)
    );
    assert_eq!(
        parent_stage
            .prim(member_source_path.as_str())?
            .type_name()?
            .as_deref(),
        Some("SkelRoot")
    );
    Ok(())
}

fn audit_fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/usd_semantic/tests/fixtures/source_export_audit")
        .join(name)
}

fn collect_layer_prim_children(
    layer: &openusd::sdf::Layer,
) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    let data = layer.data();
    let mut parents: Vec<openusd::sdf::Path> = data
        .spec_paths()
        .into_iter()
        .filter(|path| data.spec_type(path) == Some(openusd::sdf::SpecType::Prim))
        .collect();
    parents.sort();
    parents.insert(0, openusd::sdf::Path::abs_root());

    let mut children = std::collections::BTreeMap::new();
    for parent in parents {
        if let Some(openusd::vt::Value::TokenVec(tokens)) = data
            .try_field(&parent, openusd::sdf::ChildrenKey::PrimChildren.as_str())?
            .as_deref()
        {
            children.insert(
                parent.as_str().to_owned(),
                tokens
                    .iter()
                    .map(|token| token.as_str().to_owned())
                    .collect(),
            );
        }
    }
    Ok(children)
}

fn read_layer_nemeton_dict(
    layer: &openusd::sdf::Layer,
    prim_path: &str,
) -> Result<Option<std::collections::BTreeMap<String, String>>> {
    let sdf_path = openusd::sdf::Path::new(prim_path)?;
    let custom_data_field = layer
        .data()
        .try_field(&sdf_path, openusd::sdf::FieldKey::CustomData.as_str())?;
    let Some(openusd::vt::Value::Dictionary(custom_data)) = custom_data_field.as_deref() else {
        return Ok(None);
    };
    let Some(openusd::vt::Value::Dictionary(nemeton)) =
        custom_data.get(usd_semantic::NEMETON_CUSTOM_DATA_KEY)
    else {
        return Ok(None);
    };
    let mut out = std::collections::BTreeMap::new();
    for (key, value) in nemeton {
        if let openusd::vt::Value::String(text) = value {
            out.insert(key.clone(), text.clone());
        }
    }
    Ok(Some(out))
}

fn read_stage_nemeton_id(stage: &Stage, prim_path: &str) -> Result<Option<String>> {
    use openusd::usd::Object;

    let prim = stage.prim(prim_path)?;
    let Some(custom_data) = prim.custom_data()? else {
        return Ok(None);
    };
    let Some(openusd::vt::Value::Dictionary(nemeton)) =
        custom_data.get(usd_semantic::NEMETON_CUSTOM_DATA_KEY)
    else {
        return Ok(None);
    };
    Ok(match nemeton.get("id") {
        Some(openusd::vt::Value::String(id)) => Some(id.clone()),
        _ => None,
    })
}

fn is_lowercase_sha_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[test]
fn native_usd_revit_hoops_cad_import_enriches_canonical_layer_and_records_provenance() -> Result<()>
{
    let project = tempdir()?;
    let source_dir = tempdir()?;
    let source_path = source_dir.path().join("revit_hoops_cad_sample.usda");
    fs::copy(
        audit_fixture_path("revit_hoops_cad_sample.usda"),
        &source_path,
    )?;

    let baseline_layer = openusd::sdf::Layer::open(source_path.to_str().expect("UTF-8 path"))?;
    let baseline_children = collect_layer_prim_children(&baseline_layer)?;

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Revit HOOPS Import Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&source_path)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: source_path,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    assert!(!project.path().join(".git").exists());

    let persisted = ManifestStore::read_validated(project.path())?;
    let entry = persisted
        .model(published.id)
        .expect("published model entry must exist in project.json");
    let provenance = entry
        .engineering_profile
        .as_ref()
        .expect("Revit HOOPS CAD import must record engineering_profile provenance");
    assert_eq!(provenance.profile_id, "revit_hoops_cad");
    assert_eq!(provenance.profile_version, "1.0.0");
    assert!(is_lowercase_sha_hex(&provenance.profile_hash));
    assert!(
        provenance
            .normalization_recipe_hash
            .as_deref()
            .is_some_and(is_lowercase_sha_hex),
        "normalization_recipe_hash must be persisted as 64-char lowercase hex"
    );
    assert_eq!(provenance.source_system, "revit");
    assert_eq!(provenance.enriched_instance_count, 8);
    assert_eq!(provenance.derived_type_count, 6);
    assert_eq!(
        published.manifest.models[0].engineering_profile.as_ref(),
        Some(provenance)
    );

    let canonical_model_path = project
        .path()
        .join("imports/models")
        .join(published.id.to_string())
        .join("model.usda");
    assert!(canonical_model_path.is_file());
    assert!(fs::read_to_string(&canonical_model_path)?.starts_with("#usda"));

    let canonical_layer =
        openusd::sdf::Layer::open(canonical_model_path.to_str().expect("UTF-8 path"))?;
    let mut expected_children = baseline_children;
    expected_children.insert(
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01".to_owned(),
        vec![
            "Doors".to_owned(),
            "Floors".to_owned(),
            "GenericModels".to_owned(),
            "Pipes".to_owned(),
            "Walls".to_owned(),
        ],
    );
    expected_children.insert(
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Floors/Floor/Slab_Concrete_250mm_1"
            .to_owned(),
        vec!["Mesh_Deck".to_owned(), "Mesh_Top".to_owned()],
    );
    assert_eq!(
        collect_layer_prim_children(&canonical_layer)?,
        expected_children
    );

    let expected_prims = [
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01",
            "11111111-1111-4111-8111-111111111111-00000101",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_1",
            "11111111-1111-4111-8111-111111111111-00010001",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_2",
            "11111111-1111-4111-8111-111111111111-00010002",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Floors/Floor/Slab_Concrete_250mm_1",
            "11111111-1111-4111-8111-111111111111-00020001",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Doors/SingleFlushDoor/Door_900x2100_1",
            "11111111-1111-4111-8111-111111111111-00030001",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/GenericModels/ControlMarker/Marker_NonGeo_1",
            "11111111-1111-4111-8111-111111111111-00040001",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Pipes/PipeTypes/Pipe_Run_A",
            "22222222-2222-4222-8222-222222222222-00050001",
        ),
        (
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Pipes/PipeTypes/Pipe_Run_B",
            "22222222-2222-4222-8222-222222222222-00050002",
        ),
    ];
    for (prim_path, expected_id) in expected_prims {
        let nemeton = read_layer_nemeton_dict(&canonical_layer, prim_path)?
            .expect("identified prim must carry customData.nemeton");
        assert_eq!(nemeton.get("id").map(String::as_str), Some(expected_id));
        assert_eq!(nemeton.get("source").map(String::as_str), Some("revit"));
        assert_eq!(nemeton.get("role").map(String::as_str), Some("instance"));
    }

    for generic_mesh_path in [
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_1/Mesh",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Floors/Floor/Slab_Concrete_250mm_1/Mesh_Top",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Doors/SingleFlushDoor/Door_900x2100_1/Mesh_Frame",
    ] {
        assert_eq!(
            read_layer_nemeton_dict(&canonical_layer, generic_mesh_path)?,
            None,
            "child Mesh prim {generic_mesh_path} must remain generic"
        );
    }

    let wall_length_attr = openusd::sdf::Path::new(
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_1.omni:hoops:metadata:Dimensions:Length",
    )?;
    assert_eq!(
        canonical_layer
            .data()
            .try_field(&wall_length_attr, openusd::sdf::FieldKey::Default.as_str())?
            .as_deref(),
        Some(&openusd::vt::Value::Double(6000.0))
    );
    Ok(())
}

#[test]
fn native_usd_revit_omni_plugin_binary_usdc_import_materializes_and_enriches_usda() -> Result<()> {
    let project = tempdir()?;
    let source_dir = tempdir()?;
    let fixture_path = audit_fixture_path("revit_omni_plugin_203_v1.usda");
    let usdc_source = source_dir.path().join("revit_omni_plugin_203_v1.usdc");
    let source_stage = openusd::usd::Stage::builder()
        .load(openusd::usd::InitialLoadSet::LoadNone)
        .open(fixture_path.to_str().expect("UTF-8 fixture path"))?;
    source_stage
        .root_layer()
        .export(usdc_source.to_str().expect("UTF-8 usdc path"))?;
    drop(source_stage);
    assert!(fs::read(&usdc_source)?.starts_with(b"PXR-USDC"));

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Revit OmniPlugin Binary Import Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&usdc_source)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: usdc_source,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    let persisted = ManifestStore::read_validated(project.path())?;
    let provenance = persisted
        .model(published.id)
        .and_then(|entry| entry.engineering_profile.as_ref())
        .expect("RevitOmniPlugin binary import must record engineering_profile provenance");
    assert_eq!(provenance.profile_id, "revit_omni_plugin_203");
    assert_eq!(provenance.profile_version, "1.0.0");
    assert!(is_lowercase_sha_hex(&provenance.profile_hash));
    assert!(
        provenance
            .normalization_recipe_hash
            .as_deref()
            .is_some_and(is_lowercase_sha_hex),
        "RevitOmniPlugin import must persist normalization_recipe_hash"
    );
    assert_eq!(provenance.source_system, "revit");
    assert_eq!(provenance.enriched_instance_count, 6);
    assert_eq!(provenance.derived_type_count, 4);
    assert!(!project.path().join(".git").exists());

    let canonical_dir = project
        .path()
        .join("imports/models")
        .join(published.id.to_string());
    let canonical_model_path = canonical_dir.join("revit_omni_plugin_203_v1.usda");
    assert!(canonical_model_path.is_file());
    assert!(!canonical_dir.join("revit_omni_plugin_203_v1.usdc").exists());
    assert!(fs::read_to_string(&canonical_model_path)?.starts_with("#usda"));

    let wrapper_path = model_wrapper_path(project.path(), published.id);
    let wrapper_stage = Stage::open(wrapper_path.to_str().expect("UTF-8 wrapper path"))?;
    assert_eq!(
        read_stage_nemeton_id(
            &wrapper_stage,
            "/ModelRoot/Source/Instances/Walls/BasicWall/Generic200mm/Elem_1001"
        )?
        .as_deref(),
        Some("1000OmniWall0000000001")
    );

    let canonical_layer =
        openusd::sdf::Layer::open(canonical_model_path.to_str().expect("UTF-8 path"))?;
    let expected_instances = [
        (
            "/SampleProject/Instances/Walls/BasicWall/Generic200mm/Elem_1001",
            "1000OmniWall0000000001",
            "1001",
        ),
        (
            "/SampleProject/Instances/Walls/BasicWall/Generic200mm/Elem_1002",
            "1000OmniWall0000000002",
            "1002",
        ),
        (
            "/SampleProject/Instances/Floors/Floor/ConcreteSlab360mm/Elem_2001",
            "1000OmniFloor000000001",
            "2001",
        ),
        (
            "/SampleProject/Instances/Levels/Level/Head8mm/Elem_3001",
            "1000OmniLevel000000001",
            "3001",
        ),
        (
            "/SampleProject/Instances/Doors/SingleFlush/Door915x2134mm/Elem_4001",
            "1000OmniDoor0000000001",
            "4001",
        ),
        (
            "/SampleProject/Instances/Doors/SingleFlush/Door915x2134mm/Elem_4002",
            "1000OmniDoor0000000002",
            "4002",
        ),
    ];
    for (prim_path, expected_guid, expected_name) in expected_instances {
        let nemeton = read_layer_nemeton_dict(&canonical_layer, prim_path)?
            .expect("RevitOmniPlugin instance must carry customData.nemeton");
        assert_eq!(nemeton.get("id").map(String::as_str), Some(expected_guid));
        assert_eq!(nemeton.get("name").map(String::as_str), Some(expected_name));
        assert_eq!(nemeton.get("source").map(String::as_str), Some("revit"));
        assert_eq!(nemeton.get("role").map(String::as_str), Some("instance"));
    }

    let data = canonical_layer.data();
    for spec_path in data.spec_paths() {
        if data.spec_type(&spec_path) == Some(openusd::sdf::SpecType::Prim)
            && spec_path.as_str().contains("/Prototypes")
        {
            assert_eq!(
                read_layer_nemeton_dict(&canonical_layer, spec_path.as_str())?,
                None,
                "prototype prim {} must remain untouched",
                spec_path.as_str()
            );
        }
    }
    Ok(())
}

#[test]
fn duplicate_id_conflict_fails_closed_without_mutating_project_manifest_or_directories()
-> Result<()> {
    let project = tempdir()?;
    let source_dir = tempdir()?;
    let conflict_raw = fs::read_to_string(audit_fixture_path("revit_duplicate_id_conflict.usda"))?;
    let conflict_with_creator = conflict_raw.replacen(
        "(\n",
        "(\n    customLayerData = {\n        string creator = \"hoops_cad_converter 11.3.0+synthetic\"\n    }\n",
        1,
    );
    let conflict_source = source_dir.path().join("revit_duplicate_id_conflict.usda");
    fs::write(&conflict_source, conflict_with_creator)?;

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Duplicate Conflict Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    let manifest_path = crate::project::catalog::manifest_store::manifest_path(project.path());
    let preimage = fs::read(&manifest_path)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&conflict_source)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: conflict_source,
        inspection,
    })?;
    let result = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    });
    assert!(
        result.is_err(),
        "duplicate engineering IDs must fail closed during Model publication"
    );

    assert_eq!(fs::read(&manifest_path)?, preimage);
    assert!(!project.path().join("models").exists());
    assert!(!project.path().join("imports/models").exists());
    Ok(())
}

#[test]
fn single_enriched_revit_model_placed_twice_in_one_scene_shares_canonical_identity_without_collision()
-> Result<()> {
    let project = tempdir()?;
    let source_dir = tempdir()?;
    let source_path = source_dir.path().join("revit_hoops_cad_sample.usda");
    fs::copy(
        audit_fixture_path("revit_hoops_cad_sample.usda"),
        &source_path,
    )?;

    let parent_id = SceneId::new_v4();
    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Repeated Placement Project",
        ProjectRoot::Scene(parent_id),
        vec![usd_project::SceneManifestEntry {
            id: parent_id,
            storage_key: StorageKey::new(parent_id.to_string())?,
            display_name: "Parent Scene".to_owned(),
        }],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    scene_authoring::author_scene_atomic(project.path(), parent_id)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&source_path)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: source_path,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: false,
        placement: Some(ModelPlacement {
            parent_scene_id: parent_id,
            parent_members: &[],
            transform: ScenePlacementTransform::IDENTITY,
        }),
    })?;
    let placement_one = published
        .placement
        .expect("initial Model publication into parent Scene must return placement");
    let placement_two = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(published.id),
        name: Some("revit_hoops_cad_sample_second".to_owned()),
        transform: ScenePlacementTransform([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 10.0, 0.0, 0.0, 1.0,
        ]),
    };
    assert_ne!(placement_one.id, placement_two.id);
    assert_eq!(placement_one.target, placement_two.target);

    let parent_scene_path = scene_authoring::scene_path(project.path(), parent_id);
    scene_authoring::replace_scene_members_atomic(
        &parent_scene_path,
        project.path(),
        parent_id,
        &[placement_one.clone(), placement_two.clone()],
    )?;

    // Canonical model file contains exactly one set of 8 customData.nemeton records.
    let canonical_model_path = project
        .path()
        .join("imports/models")
        .join(published.id.to_string())
        .join("model.usda");
    let canonical_layer =
        openusd::sdf::Layer::open(canonical_model_path.to_str().expect("UTF-8 path"))?;
    let mut canonical_enriched_count = 0usize;
    for spec_path in canonical_layer.data().spec_paths() {
        if canonical_layer.data().spec_type(&spec_path) == Some(openusd::sdf::SpecType::Prim)
            && read_layer_nemeton_dict(&canonical_layer, spec_path.as_str())?.is_some()
        {
            canonical_enriched_count += 1;
        }
    }
    assert_eq!(canonical_enriched_count, 8);

    // Composed parent Scene exposes two distinct placement paths carrying identical
    // canonical customData.nemeton.id values with distinct SceneMemberIds.
    let parent_stage = Stage::open(parent_scene_path.to_str().expect("UTF-8 scene path"))?;
    let member_one_root = scene_authoring::scene_member_path(placement_one.id);
    let member_two_root = scene_authoring::scene_member_path(placement_two.id);
    assert_ne!(member_one_root, member_two_root);

    let wall_suffix = "Source/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_1";
    let level_suffix = "Source/SiteRoot/BuildingRoot/Level_01";
    let expected_wall_id = "11111111-1111-4111-8111-111111111111-00010001";
    let expected_level_id = "11111111-1111-4111-8111-111111111111-00000101";

    assert_eq!(
        read_stage_nemeton_id(&parent_stage, &format!("{member_one_root}/{wall_suffix}"))?
            .as_deref(),
        Some(expected_wall_id)
    );
    assert_eq!(
        read_stage_nemeton_id(&parent_stage, &format!("{member_two_root}/{wall_suffix}"))?
            .as_deref(),
        Some(expected_wall_id)
    );
    assert_eq!(
        read_stage_nemeton_id(&parent_stage, &format!("{member_one_root}/{level_suffix}"))?
            .as_deref(),
        Some(expected_level_id)
    );
    assert_eq!(
        read_stage_nemeton_id(&parent_stage, &format!("{member_two_root}/{level_suffix}"))?
            .as_deref(),
        Some(expected_level_id)
    );
    Ok(())
}

#[test]
fn legacy_unqualified_usd_import_publishes_without_profile_and_preserves_custom_data() -> Result<()>
{
    let project = tempdir()?;
    let source_dir = tempdir()?;
    let source_path = source_dir
        .path()
        .join("revit_legacy_connector_unqualified.usda");
    fs::copy(
        audit_fixture_path("revit_legacy_connector_unqualified.usda"),
        &source_path,
    )?;

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Legacy Generic USD Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&source_path)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: source_path,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    assert_eq!(published.manifest.models[0].engineering_profile, None);
    let persisted = ManifestStore::read_validated(project.path())?;
    assert_eq!(
        persisted
            .model(published.id)
            .expect("published legacy model must exist")
            .engineering_profile,
        None
    );
    let manifest_json = fs::read_to_string(
        crate::project::catalog::manifest_store::manifest_path(project.path()),
    )?;
    assert!(!manifest_json.contains("engineering_profile"));

    let canonical_model_path = project
        .path()
        .join("imports/models")
        .join(published.id.to_string())
        .join("model.usda");
    let canonical_layer =
        openusd::sdf::Layer::open(canonical_model_path.to_str().expect("UTF-8 path"))?;
    let data = canonical_layer.data();
    for spec_path in data.spec_paths() {
        if data.spec_type(&spec_path) == Some(openusd::sdf::SpecType::Prim) {
            assert_eq!(
                read_layer_nemeton_dict(&canonical_layer, spec_path.as_str())?,
                None,
                "legacy generic import must inject zero customData.nemeton"
            );
        }
    }

    let mesh_path = openusd::sdf::Path::new(
        "/World/LegacyProject/Geometry/Walls/BasicWall/Generic_200mm/Walls_150637/DefaultWall_25",
    )?;
    let custom_data_field =
        data.try_field(&mesh_path, openusd::sdf::FieldKey::CustomData.as_str())?;
    let Some(openusd::vt::Value::Dictionary(custom_data)) = custom_data_field.as_deref() else {
        panic!("expected preserved Revit customData dictionary on legacy mesh");
    };
    let Some(openusd::vt::Value::Dictionary(revit_dict)) = custom_data.get("Revit") else {
        panic!("expected Revit customData sub-dictionary");
    };
    assert_eq!(
        revit_dict.get("materialClass"),
        Some(&openusd::vt::Value::String("Default".to_owned()))
    );
    Ok(())
}

fn export_usda_text_to_usdc(directory: &Path, stem: &str, usda_text: &str) -> Result<PathBuf> {
    let temp_usda = directory.join(format!("{stem}.usda"));
    let usdc_path = directory.join(format!("{stem}.usdc"));
    fs::write(&temp_usda, usda_text)?;
    let stage = openusd::usd::Stage::builder()
        .load(openusd::usd::InitialLoadSet::LoadNone)
        .open(temp_usda.to_str().expect("UTF-8 temp usda path"))?;
    stage
        .root_layer()
        .export(usdc_path.to_str().expect("UTF-8 usdc path"))?;
    drop(stage);
    fs::remove_file(&temp_usda)?;
    assert!(fs::read(&usdc_path)?.starts_with(b"PXR-USDC"));
    Ok(usdc_path)
}

#[test]
fn native_usd_revit_omni_plugin_with_looks_and_optional_mdl_assets_imports_and_enriches()
-> Result<()> {
    let project = tempdir()?;
    let source_dir = tempdir()?;

    let looks_usda = r#"#usda 1.0
(
    defaultPrim = "Looks"
)

def Scope "Looks"
{
    def Material "GenericWallMat"
    {
        def Shader "Shader"
        {
            uniform asset info:mdl:sourceAsset = @OmniPBR.mdl@
        }
    }

    def Material "GlazingMat"
    {
        def Shader "Shader"
        {
            uniform asset info:mdl:sourceAsset = @OmniGlass.mdl@
        }
    }
}
"#;
    export_usda_text_to_usdc(source_dir.path(), "Looks", looks_usda)?;

    let fixture_text = fs::read_to_string(audit_fixture_path("revit_omni_plugin_203_v1.usda"))?;
    let root_with_looks = fixture_text.replacen(
        "    def Scope \"Instances\"",
        "    def Scope \"Looks\" (\n        prepend references = @./Looks.usdc@</Looks>\n    )\n    {\n    }\n\n    def Scope \"Instances\"",
        1,
    );
    let root_usdc =
        export_usda_text_to_usdc(source_dir.path(), "revit_omni_with_looks", &root_with_looks)?;

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Revit OmniPlugin Looks MDL Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&root_usdc)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: root_usdc,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    let persisted = ManifestStore::read_validated(project.path())?;
    let provenance = persisted
        .model(published.id)
        .and_then(|entry| entry.engineering_profile.as_ref())
        .expect(
            "RevitOmniPlugin import with Looks.usdc must record engineering_profile provenance",
        );
    assert_eq!(provenance.profile_id, "revit_omni_plugin_203");
    assert_eq!(provenance.profile_version, "1.0.0");
    assert!(is_lowercase_sha_hex(&provenance.profile_hash));
    assert!(
        provenance
            .normalization_recipe_hash
            .as_deref()
            .is_some_and(is_lowercase_sha_hex),
        "RevitOmniPlugin import must persist normalization_recipe_hash"
    );
    assert_eq!(provenance.source_system, "revit");
    assert_eq!(provenance.enriched_instance_count, 6);
    assert_eq!(provenance.derived_type_count, 4);
    assert!(!project.path().join(".git").exists());

    let canonical_dir = project
        .path()
        .join("imports/models")
        .join(published.id.to_string());
    let canonical_root = canonical_dir.join("revit_omni_with_looks.usda");
    let canonical_looks = canonical_dir.join("Looks.usda");
    assert!(canonical_root.is_file());
    assert!(canonical_looks.is_file());
    assert!(!canonical_dir.join("revit_omni_with_looks.usdc").exists());
    assert!(!canonical_dir.join("Looks.usdc").exists());

    let root_text = fs::read_to_string(&canonical_root)?;
    let looks_text = fs::read_to_string(&canonical_looks)?;
    assert!(root_text.starts_with("#usda"));
    assert!(looks_text.starts_with("#usda"));
    assert!(looks_text.contains("@OmniPBR.mdl@"));
    assert!(looks_text.contains("@OmniGlass.mdl@"));

    let canonical_layer =
        openusd::sdf::Layer::open(canonical_root.to_str().expect("UTF-8 canonical root path"))?;
    let canonical_children = collect_layer_prim_children(&canonical_layer)?;
    assert_eq!(
        canonical_children
            .get("/SampleProject/Instances")
            .map(Vec::as_slice),
        Some(
            &[
                "Doors".to_owned(),
                "Floors".to_owned(),
                "Levels".to_owned(),
                "Walls".to_owned(),
            ][..]
        )
    );
    assert_eq!(
        canonical_children
            .get("/SampleProject/Prototypes")
            .map(Vec::as_slice),
        Some(&["Levels".to_owned(), "Doors".to_owned()][..]),
        "excluded Prototypes subtree must retain original child declaration order"
    );
    for (prim_path, expected_guid) in [
        (
            "/SampleProject/Instances/Walls/BasicWall/Generic200mm/Elem_1001",
            "1000OmniWall0000000001",
        ),
        (
            "/SampleProject/Instances/Walls/BasicWall/Generic200mm/Elem_1002",
            "1000OmniWall0000000002",
        ),
        (
            "/SampleProject/Instances/Floors/Floor/ConcreteSlab360mm/Elem_2001",
            "1000OmniFloor000000001",
        ),
        (
            "/SampleProject/Instances/Levels/Level/Head8mm/Elem_3001",
            "1000OmniLevel000000001",
        ),
        (
            "/SampleProject/Instances/Doors/SingleFlush/Door915x2134mm/Elem_4001",
            "1000OmniDoor0000000001",
        ),
        (
            "/SampleProject/Instances/Doors/SingleFlush/Door915x2134mm/Elem_4002",
            "1000OmniDoor0000000002",
        ),
    ] {
        let nemeton = read_layer_nemeton_dict(&canonical_layer, prim_path)?
            .expect("instance prim must carry customData.nemeton");
        assert_eq!(nemeton.get("id").map(String::as_str), Some(expected_guid));
    }

    let wrapper_path = model_wrapper_path(project.path(), published.id);
    let wrapper_stage = Stage::open(wrapper_path.to_str().expect("UTF-8 wrapper path"))?;
    assert!(
        wrapper_stage.composition_errors().is_empty(),
        "published wrapper stage must compose cleanly without errors: {:?}",
        wrapper_stage.composition_errors()
    );
    assert_eq!(
        read_stage_nemeton_id(
            &wrapper_stage,
            "/ModelRoot/Source/Instances/Walls/BasicWall/Generic200mm/Elem_1001"
        )?
        .as_deref(),
        Some("1000OmniWall0000000001")
    );
    assert!(
        wrapper_stage
            .prim("/ModelRoot/Source/Looks/GenericWallMat")?
            .is_defined()?
    );
    assert!(
        wrapper_stage
            .prim("/ModelRoot/Source/Looks/GlazingMat")?
            .is_defined()?
    );
    Ok(())
}

#[test]
fn native_usd_revit_omni_plugin_missing_required_sublayer_fails_closed() -> Result<()> {
    let project = tempdir()?;
    let source_dir = tempdir()?;

    let sublayer_usdc = export_usda_text_to_usdc(
        source_dir.path(),
        "MissingSublayer",
        "#usda 1.0\n( defaultPrim = \"Extra\" )\ndef Scope \"Extra\" {}\n",
    )?;
    let fixture_text = fs::read_to_string(audit_fixture_path("revit_omni_plugin_203_v1.usda"))?;
    let root_with_sublayer = fixture_text.replacen(
        "    defaultPrim = \"SampleProject\"",
        "    defaultPrim = \"SampleProject\"\n    subLayers = [@./MissingSublayer.usdc@]",
        1,
    );
    let root_usdc = export_usda_text_to_usdc(
        source_dir.path(),
        "revit_omni_missing_sublayer",
        &root_with_sublayer,
    )?;

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Revit Missing Sublayer Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;
    let manifest_path = crate::project::catalog::manifest_store::manifest_path(project.path());
    let preimage = fs::read(&manifest_path)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&root_usdc)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: root_usdc.clone(),
        inspection,
    })?;

    // Remove the required sublayer so both direct canonical native materialization
    // and Model wrapper publication must fail closed.
    fs::remove_file(&sublayer_usdc)?;

    let direct_dest = tempdir()?;
    let direct_err = materialize_canonical_source_closure_with_default_resolver(
        &root_usdc,
        &direct_dest.path().join("canonical"),
    )
    .expect_err("missing required sublayer must fail canonical native materialization");
    assert!(
        format!("{direct_err:#}").contains("unresolved required dependencies"),
        "unexpected error: {direct_err:#}"
    );

    let publish_result = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    });
    assert!(
        publish_result.is_err(),
        "missing required sublayer must fail closed during Model publication"
    );
    assert_eq!(fs::read(&manifest_path)?, preimage);
    assert!(!project.path().join("models").exists());
    assert!(!project.path().join("imports/models").exists());
    Ok(())
}

#[test]
fn generic_usd_import_with_unsorted_siblings_preserves_declaration_order() -> Result<()> {
    let project = tempdir()?;
    let source_dir = tempdir()?;
    let source_path = source_dir.path().join("generic_unsorted.usda");
    fs::write(
        &source_path,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)

def Xform "SceneRoot"
{
    def Xform "Z_Prim" {}
    def Xform "A_Prim" {}
}
"#,
    )?;

    let base = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Generic Unsorted Project",
        ProjectRoot::Empty,
        vec![],
        vec![],
    );
    ManifestStore::write_manifest_atomic(project.path(), &base)?;

    let importer = UsdModelImporter;
    let inspection = importer.inspect(&source_path)?;
    let prepared = importer.prepare(ModelImportRequest {
        source: source_path,
        inspection,
    })?;
    let published = publish_wrapper_for_test(ModelWrapperRequest {
        project_root: project.path(),
        base_manifest: &base,
        prepared: &prepared,
        set_as_root: true,
        placement: None,
    })?;

    assert!(!project.path().join(".git").exists());
    assert_eq!(published.manifest.models[0].engineering_profile, None);

    let canonical_model_path = project
        .path()
        .join("imports/models")
        .join(published.id.to_string())
        .join("model.usda");
    let canonical_layer =
        openusd::sdf::Layer::open(canonical_model_path.to_str().expect("UTF-8 path"))?;
    let children = collect_layer_prim_children(&canonical_layer)?;
    assert_eq!(
        children.get("/SceneRoot").map(Vec::as_slice),
        Some(&["Z_Prim".to_owned(), "A_Prim".to_owned()][..]),
        "generic USD import must never automatically reorder siblings"
    );
    Ok(())
}
