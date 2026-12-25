//! Integration tests for declarative engineering import profiles, registry
//! loading, canonical hashing, and owned-layer enrichment invariants.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use openusd::sdf::{ChildrenKey, FieldKey, Layer, Path as SdfPath, SpecType};
use openusd::vt::Value;
use tempfile::TempDir;
use usd_model::{EngineeringEntityKey, EngineeringRole, SourceDocumentScope};
use usd_semantic::{
    EnrichmentDiagnostic, EnrichmentError, EnrichmentOutcome, NEMETON_CUSTOM_DATA_KEY,
    NormalizationSkipReason, ProfileRegistry, ProfileRegistryError, ProfileValidationError,
    ValidatedEngineeringProfile, enrich_canonical_closure,
};

const HOOPS_CAD_FIXTURE: &str = "source_export_audit/revit_hoops_cad_sample.usda";
const OMNI_PLUGIN_V1_FIXTURE: &str = "source_export_audit/revit_omni_plugin_203_v1.usda";
const DUPLICATE_CONFLICT_FIXTURE: &str = "source_export_audit/revit_duplicate_id_conflict.usda";
const LEGACY_UNQUALIFIED_FIXTURE: &str =
    "source_export_audit/revit_legacy_connector_unqualified.usda";

const HOOPS_PROFILE_JSON: &str = include_str!("../../../import_profiles/revit_hoops_cad.json");
const OMNI_PROFILE_JSON: &str = include_str!("../../../import_profiles/revit_omni_plugin_203.json");

fn fixture_path(relative: &str) -> PathBuf {
    usd_support::resolve_crate_fixture_path(env!("CARGO_MANIFEST_DIR"), relative)
}

fn copy_fixture_to(dir: &Path, relative: &str, filename: &str) -> Result<PathBuf> {
    let dest = dir.join(filename);
    fs::copy(fixture_path(relative), &dest)?;
    Ok(dest)
}

fn test_scope(label: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(label).expect("valid source document scope")
}

fn read_prim_children_snapshot(path: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let layer = Layer::open(path.to_str().expect("UTF-8 layer path"))?;
    let data = layer.data();
    let mut result = BTreeMap::new();
    let mut parents: Vec<SdfPath> = data
        .spec_paths()
        .into_iter()
        .filter(|spec| data.spec_type(spec) == Some(SpecType::Prim))
        .collect();
    parents.sort();
    parents.insert(0, SdfPath::abs_root());
    for parent in parents {
        if let Some(Value::TokenVec(tokens)) = data
            .try_field(&parent, ChildrenKey::PrimChildren.as_str())?
            .as_deref()
        {
            result.insert(
                parent.as_str().to_owned(),
                tokens.iter().map(|tok| tok.as_str().to_owned()).collect(),
            );
        }
    }
    Ok(result)
}

fn read_nemeton_dict(layer: &Layer, prim_path: &str) -> Result<Option<BTreeMap<String, String>>> {
    let sdf_path = SdfPath::new(prim_path)?;
    let custom_data_field = layer
        .data()
        .try_field(&sdf_path, FieldKey::CustomData.as_str())?;
    let Some(Value::Dictionary(custom_data)) = custom_data_field.as_deref() else {
        return Ok(None);
    };
    let Some(Value::Dictionary(nemeton)) = custom_data.get(NEMETON_CUSTOM_DATA_KEY) else {
        return Ok(None);
    };
    let mut out = BTreeMap::new();
    for (key, value) in nemeton {
        if let Value::String(text) = value {
            out.insert(key.clone(), text.clone());
        }
    }
    Ok(Some(out))
}

fn mutate_hoops_profile(mutator: impl FnOnce(&mut serde_json::Value)) -> String {
    let mut value: serde_json::Value =
        serde_json::from_str(HOOPS_PROFILE_JSON).expect("built-in HOOPS profile is valid JSON");
    mutator(&mut value);
    serde_json::to_string_pretty(&value).expect("serialize mutated profile")
}

#[test]
fn builtin_profiles_validate_hash_deterministically_and_match_expected_creators() -> Result<()> {
    let first = ProfileRegistry::load_builtin()?;
    let second = ProfileRegistry::load_builtin()?;

    let hoops_1 = first
        .match_layer_creator(Some("hoops_cad_converter 11.3.0+synthetic"), None)?
        .expect("HOOPS CAD creator should match revit_hoops_cad");
    let hoops_2 = second
        .match_layer_creator(Some("hoops_cad_converter 11.3.0+synthetic"), None)?
        .expect("HOOPS CAD creator should match on reload");
    assert_eq!(hoops_1.profile().profile_id, "revit_hoops_cad");
    assert_eq!(hoops_1.profile().profile_version, "1.0.0");
    assert_eq!(hoops_1.profile().source_system, "revit");
    assert_eq!(hoops_1.profile_hash(), hoops_2.profile_hash());

    let omni_1 = first
        .match_layer_creator(Some("Revit 2024 via RevitOmniPlugin 203.0"), None)?
        .expect("RevitOmniPlugin 203 creator should match revit_omni_plugin_203");
    let omni_2 = second
        .match_layer_creator(Some("Revit 2024 via RevitOmniPlugin 203.0"), None)?
        .expect("RevitOmniPlugin 203 creator should match on reload");
    assert_eq!(omni_1.profile().profile_id, "revit_omni_plugin_203");
    assert_eq!(omni_1.profile().profile_version, "1.0.0");
    assert_eq!(omni_1.profile_hash(), omni_2.profile_hash());
    assert_ne!(hoops_1.profile_hash(), omni_1.profile_hash());

    // Unmatched and legacy creators return None without error.
    assert!(first.match_layer_creator(None, None)?.is_none());
    assert!(
        first
            .match_layer_creator(Some("LegacyExporter 1.0"), None)?
            .is_none()
    );
    assert!(
        first
            .matches_layer_file(&fixture_path(HOOPS_CAD_FIXTURE), None)?
            .is_some_and(|p| p.profile().profile_id == "revit_hoops_cad")
    );
    assert!(
        first
            .matches_layer_file(&fixture_path(OMNI_PLUGIN_V1_FIXTURE), None)?
            .is_some_and(|p| p.profile().profile_id == "revit_omni_plugin_203")
    );
    assert!(
        first
            .matches_layer_file(&fixture_path(LEGACY_UNQUALIFIED_FIXTURE), None)?
            .is_none()
    );
    Ok(())
}

#[test]
fn invalid_profile_json_documents_and_directories_fail_closed() -> Result<()> {
    // Unknown field is rejected by deny_unknown_fields.
    let unknown_field = mutate_hoops_profile(|v| {
        v.as_object_mut()
            .expect("root object")
            .insert("unexpected_key".to_owned(), serde_json::json!(true));
    });
    assert!(matches!(
        ValidatedEngineeringProfile::from_json_str(&unknown_field),
        Err(ProfileValidationError::JsonParse(_))
    ));

    // Unsupported schema_version.
    let bad_schema = mutate_hoops_profile(|v| {
        v["schema_version"] = serde_json::json!(2);
    });
    assert!(matches!(
        ValidatedEngineeringProfile::from_json_str(&bad_schema),
        Err(ProfileValidationError::UnsupportedSchemaVersion { found: 2 })
    ));

    // Empty selector (both creator matchers null).
    let empty_selector = mutate_hoops_profile(|v| {
        v["selector"]["layer_creator_prefix"] = serde_json::Value::Null;
        v["selector"]["layer_creator_contains"] = serde_json::Value::Null;
    });
    assert!(matches!(
        ValidatedEngineeringProfile::from_json_str(&empty_selector),
        Err(ProfileValidationError::EmptySelector)
    ));

    // Non-def specifier rejected.
    let over_specifier = mutate_hoops_profile(|v| {
        v["boundary"]["allowed_specifiers"] = serde_json::json!(["over"]);
    });
    assert!(matches!(
        ValidatedEngineeringProfile::from_json_str(&over_specifier),
        Err(ProfileValidationError::UnsupportedSpecifier { specifier: "over" })
    ));

    // exclude_non_owned_layers = false rejected.
    let non_owned_allowed = mutate_hoops_profile(|v| {
        v["exclusions"]["exclude_non_owned_layers"] = serde_json::json!(false);
    });
    assert!(matches!(
        ValidatedEngineeringProfile::from_json_str(&non_owned_allowed),
        Err(ProfileValidationError::NonOwnedLayersNotExcluded)
    ));

    // Shell / expression syntax in attribute names rejected.
    for bad_attr in ["$(whoami)", "foo;bar", "omni::double", ":leading", "a b"] {
        let mutated = mutate_hoops_profile(|v| {
            v["identity"]["instance_id_attribute"] = serde_json::json!(bad_attr);
        });
        assert!(
            matches!(
                ValidatedEngineeringProfile::from_json_str(&mutated),
                Err(ProfileValidationError::InvalidField {
                    field: "identity.instance_id_attribute",
                    ..
                })
            ),
            "attribute '{bad_attr}' must be rejected"
        );
    }

    // Invalid semver profile_version rejected.
    for bad_ver in ["1.0", "1.0.x", "v1.0.0", ""] {
        let mutated = mutate_hoops_profile(|v| {
            v["profile_version"] = serde_json::json!(bad_ver);
        });
        assert!(
            matches!(
                ValidatedEngineeringProfile::from_json_str(&mutated),
                Err(ProfileValidationError::InvalidField {
                    field: "profile_version",
                    ..
                })
            ),
            "profile_version '{bad_ver}' must be rejected"
        );
    }

    // Directory with duplicate profile_id fails closed.
    let dup_dir = TempDir::new()?;
    fs::write(dup_dir.path().join("a.json"), HOOPS_PROFILE_JSON)?;
    fs::write(dup_dir.path().join("b.json"), HOOPS_PROFILE_JSON)?;
    assert!(matches!(
        ProfileRegistry::load_from_directory(dup_dir.path()),
        Err(ProfileRegistryError::DuplicateProfileId { ref profile_id, .. })
            if profile_id == "revit_hoops_cad"
    ));

    // Directory with malformed JSON fails closed.
    let bad_dir = TempDir::new()?;
    fs::write(bad_dir.path().join("broken.json"), "{ not valid json")?;
    assert!(matches!(
        ProfileRegistry::load_from_directory(bad_dir.path()),
        Err(ProfileRegistryError::Validation { .. })
    ));

    // Empty directory fails closed.
    let empty_dir = TempDir::new()?;
    assert!(matches!(
        ProfileRegistry::load_from_directory(empty_dir.path()),
        Err(ProfileRegistryError::InvalidDirectory { .. })
    ));

    Ok(())
}

#[test]
fn hoops_cad_sample_enriches_all_eight_identified_prims_and_normalizes_siblings() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = copy_fixture_to(dir.path(), HOOPS_CAD_FIXTURE, "model.usda")?;
    let before_children = read_prim_children_snapshot(&layer_path)?;

    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("hoops-sample-doc");
    let outcome = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &scope,
        Some("usdz"),
        &registry,
    )?;

    let EnrichmentOutcome::Enriched(report) = outcome else {
        panic!("HOOPS CAD sample must match revit_hoops_cad profile");
    };
    assert_eq!(report.profile_id, "revit_hoops_cad");
    assert_eq!(report.profile_version, "1.0.0");
    assert_eq!(report.source_system, "revit");
    assert_eq!(report.enriched_prims.len(), 8);
    assert_eq!(report.derived_types.len(), 6);
    assert_eq!(report.already_enriched_count, 0);
    assert!(report.unqualified_diagnostics.is_empty());
    assert_eq!(report.normalization_recipe_hash.to_hex().len(), 64);

    let enriched_paths: BTreeSet<&str> = report
        .enriched_prims
        .iter()
        .map(|rec| rec.prim_path.as_str())
        .collect();
    for expected_path in [
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_1",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_2",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Floors/Floor/Slab_Concrete_250mm_1",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Doors/SingleFlushDoor/Door_900x2100_1",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/GenericModels/ControlMarker/Marker_NonGeo_1",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Pipes/PipeTypes/Pipe_Run_A",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Pipes/PipeTypes/Pipe_Run_B",
    ] {
        assert!(
            enriched_paths.contains(expected_path),
            "expected identified prim {expected_path} to be enriched"
        );
    }

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 layer path"))?;
    for record in &report.enriched_prims {
        assert_eq!(record.display_name, None);
        assert!(!record.already_enriched);
        let parsed = EngineeringEntityKey::parse_entity_key(&record.entity_key)
            .expect("entity key must parse back to EngineeringEntityKey");
        assert_eq!(parsed.source_scope().as_str(), "hoops-sample-doc");
        assert_eq!(parsed.source_system(), "revit");
        assert_eq!(parsed.role(), EngineeringRole::Instance);
        assert_eq!(parsed.native_id(), record.native_id);

        let nemeton = read_nemeton_dict(&reopened, &record.prim_path)?
            .expect("enriched prim must carry customData.nemeton");
        assert_eq!(
            nemeton.get("id").map(String::as_str),
            Some(record.native_id.as_str())
        );
        assert_eq!(nemeton.get("source").map(String::as_str), Some("revit"));
        assert_eq!(nemeton.get("role").map(String::as_str), Some("instance"));
        assert!(
            !nemeton.contains_key("name"),
            "revit_hoops_cad profile must not author customData.nemeton.name"
        );
    }

    // Derived types index instances without authoring synthetic type prims.
    let wall_type = report
        .derived_types
        .iter()
        .find(|ty| ty.native_type_id == "0000HoopsTypeWall20001")
        .expect("wall derived type record");
    assert_eq!(wall_type.type_name.as_deref(), Some("Exterior 200mm"));
    assert_eq!(wall_type.instance_keys.len(), 2);

    let pipe_type = report
        .derived_types
        .iter()
        .find(|ty| ty.native_type_id == "0000HoopsTypePipe00001")
        .expect("pipe derived type record");
    assert_eq!(pipe_type.instance_keys.len(), 2);

    // Structural wrappers and child Mesh prims remain generic with no customData.nemeton.
    for generic_path in [
        "/SampleBuilding",
        "/SampleBuilding/SiteRoot",
        "/SampleBuilding/SiteRoot/BuildingRoot",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Floors/Floor/Slab_Concrete_250mm_1/Mesh_Top",
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Doors/SingleFlushDoor/Door_900x2100_1/Mesh_Frame",
    ] {
        assert_eq!(
            read_nemeton_dict(&reopened, generic_path)?,
            None,
            "generic prim {generic_path} must not receive customData.nemeton"
        );
    }

    // Safe sibling sorting deterministically normalizes eligible parents when permitted.
    let level_path = "/SampleBuilding/SiteRoot/BuildingRoot/Level_01";
    let slab_path =
        "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Floors/Floor/Slab_Concrete_250mm_1";
    assert_eq!(
        before_children.get(level_path).map(Vec::as_slice),
        Some(
            &[
                "Walls".to_owned(),
                "Floors".to_owned(),
                "Doors".to_owned(),
                "GenericModels".to_owned(),
                "Pipes".to_owned(),
            ][..]
        )
    );
    assert_eq!(
        before_children.get(slab_path).map(Vec::as_slice),
        Some(&["Mesh_Top".to_owned(), "Mesh_Deck".to_owned()][..])
    );

    let after_children = read_prim_children_snapshot(&layer_path)?;
    assert_eq!(
        after_children.get(level_path).map(Vec::as_slice),
        Some(
            &[
                "Doors".to_owned(),
                "Floors".to_owned(),
                "GenericModels".to_owned(),
                "Pipes".to_owned(),
                "Walls".to_owned(),
            ][..]
        )
    );
    assert_eq!(
        after_children.get(slab_path).map(Vec::as_slice),
        Some(&["Mesh_Deck".to_owned(), "Mesh_Top".to_owned()][..])
    );

    let normalized_parent_paths: BTreeSet<&str> = report
        .normalized_parents
        .iter()
        .map(|rec| rec.parent_path.as_str())
        .collect();
    assert_eq!(
        normalized_parent_paths,
        BTreeSet::from([level_path, slab_path])
    );
    Ok(())
}

#[test]
fn hoops_cad_with_sibling_sort_disabled_enriches_identities_without_reordering() -> Result<()> {
    let profile_dir = TempDir::new()?;
    let disabled_sort_profile = mutate_hoops_profile(|v| {
        v["normalization"]["permit_safe_sibling_sort"] = serde_json::json!(false);
    });
    fs::write(
        profile_dir.path().join("revit_hoops_cad.json"),
        disabled_sort_profile,
    )?;
    let disabled_registry = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let enabled_registry = ProfileRegistry::load_builtin()?;

    let dir_disabled = TempDir::new()?;
    let layer_disabled = copy_fixture_to(dir_disabled.path(), HOOPS_CAD_FIXTURE, "model.usda")?;
    let before_children = read_prim_children_snapshot(&layer_disabled)?;

    let EnrichmentOutcome::Enriched(disabled_report) = enrich_canonical_closure(
        dir_disabled.path(),
        std::slice::from_ref(&layer_disabled),
        &test_scope("hoops-nosort-doc"),
        Some("usdz"),
        &disabled_registry,
    )?
    else {
        panic!("HOOPS CAD sample must match profile with sorting disabled");
    };
    assert_eq!(disabled_report.enriched_prims.len(), 8);
    assert!(disabled_report.normalized_parents.is_empty());
    assert!(
        disabled_report
            .normalization_diagnostics
            .iter()
            .any(|diag| {
                diag.parent_path == "/SampleBuilding/SiteRoot/BuildingRoot/Level_01"
                    && diag.reason == NormalizationSkipReason::DisabledByProfile
            }),
        "disabled sorting must emit DisabledByProfile diagnostic on multi-child parents"
    );
    assert_eq!(
        read_prim_children_snapshot(&layer_disabled)?,
        before_children,
        "primChildren order must remain untouched when permit_safe_sibling_sort is false"
    );

    let dir_enabled = TempDir::new()?;
    let layer_enabled = copy_fixture_to(dir_enabled.path(), HOOPS_CAD_FIXTURE, "model.usda")?;
    let EnrichmentOutcome::Enriched(enabled_report) = enrich_canonical_closure(
        dir_enabled.path(),
        std::slice::from_ref(&layer_enabled),
        &test_scope("hoops-nosort-doc"),
        Some("usdz"),
        &enabled_registry,
    )?
    else {
        panic!("HOOPS CAD sample must match built-in profile");
    };
    assert_ne!(
        disabled_report.normalization_recipe_hash, enabled_report.normalization_recipe_hash,
        "normalization_recipe_hash must distinguish permit_safe_sibling_sort false vs true"
    );
    Ok(())
}

#[test]
fn revit_omni_plugin_203_enriches_instances_and_leaves_prototypes_untouched() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = copy_fixture_to(dir.path(), OMNI_PLUGIN_V1_FIXTURE, "omni_v1.usda")?;

    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("omni-plugin-doc");
    let outcome = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &scope,
        Some("usdc"),
        &registry,
    )?;

    let EnrichmentOutcome::Enriched(report) = outcome else {
        panic!("RevitOmniPlugin 203 fixture must match revit_omni_plugin_203 profile");
    };
    assert_eq!(report.profile_id, "revit_omni_plugin_203");
    assert_eq!(report.source_system, "revit");
    assert_eq!(report.enriched_prims.len(), 6);
    assert_eq!(report.derived_types.len(), 4);
    assert!(report.unqualified_diagnostics.is_empty());

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 layer path"))?;
    let expected_elements: BTreeMap<&str, (&str, &str)> = BTreeMap::from([
        (
            "/SampleProject/Instances/Walls/BasicWall/Generic200mm/Elem_1001",
            ("1000OmniWall0000000001", "1001"),
        ),
        (
            "/SampleProject/Instances/Walls/BasicWall/Generic200mm/Elem_1002",
            ("1000OmniWall0000000002", "1002"),
        ),
        (
            "/SampleProject/Instances/Floors/Floor/ConcreteSlab360mm/Elem_2001",
            ("1000OmniFloor000000001", "2001"),
        ),
        (
            "/SampleProject/Instances/Levels/Level/Head8mm/Elem_3001",
            ("1000OmniLevel000000001", "3001"),
        ),
        (
            "/SampleProject/Instances/Doors/SingleFlush/Door915x2134mm/Elem_4001",
            ("1000OmniDoor0000000001", "4001"),
        ),
        (
            "/SampleProject/Instances/Doors/SingleFlush/Door915x2134mm/Elem_4002",
            ("1000OmniDoor0000000002", "4002"),
        ),
    ]);

    for (prim_path, (expected_id, expected_name)) in expected_elements {
        let nemeton = read_nemeton_dict(&reopened, prim_path)?
            .expect("instance prim must carry customData.nemeton");
        assert_eq!(nemeton.get("id").map(String::as_str), Some(expected_id));
        assert_eq!(nemeton.get("name").map(String::as_str), Some(expected_name));
        assert_eq!(nemeton.get("source").map(String::as_str), Some("revit"));
        assert_eq!(nemeton.get("role").map(String::as_str), Some("instance"));
    }

    // Prototype subtree must remain completely untouched.
    let data = reopened.data();
    for spec_path in data.spec_paths() {
        if data.spec_type(&spec_path) == Some(SpecType::Prim)
            && spec_path.as_str().contains("/Prototypes")
        {
            assert_eq!(
                read_nemeton_dict(&reopened, spec_path.as_str())?,
                None,
                "prototype prim {} must never be enriched",
                spec_path.as_str()
            );
        }
    }

    Ok(())
}

#[test]
fn unrelated_custom_data_is_preserved_and_incompatible_nemeton_fails_closed() -> Result<()> {
    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("custom-data-doc");

    // Case A: unrelated customData (Revit.materialClass) survives alongside injected nemeton.
    let preserve_dir = TempDir::new()?;
    let preserve_path = preserve_dir.path().join("preserve.usda");
    fs::write(
        &preserve_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Wall_1" (
        customData = {
            dictionary Revit = {
                string materialClass = "Concrete"
            }
        }
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00001001"
    }
}
"#,
    )?;

    let outcome = enrich_canonical_closure(
        preserve_dir.path(),
        std::slice::from_ref(&preserve_path),
        &scope,
        None,
        &registry,
    )?;
    assert!(matches!(outcome, EnrichmentOutcome::Enriched(_)));

    let reopened = Layer::open(preserve_path.to_str().expect("UTF-8 layer path"))?;
    let wall_path = SdfPath::new("/Root/Wall_1")?;
    let custom_data_field = reopened
        .data()
        .try_field(&wall_path, FieldKey::CustomData.as_str())?;
    let Some(Value::Dictionary(custom_data)) = custom_data_field.as_deref() else {
        panic!("expected customData dictionary");
    };
    let Some(Value::Dictionary(revit)) = custom_data.get("Revit") else {
        panic!("expected unrelated Revit customData dictionary to be preserved");
    };
    assert_eq!(
        revit.get("materialClass"),
        Some(&Value::String("Concrete".to_owned()))
    );
    assert!(custom_data.contains_key(NEMETON_CUSTOM_DATA_KEY));

    // Case B: conflicting customData.nemeton dictionary fails closed with zero disk mutation.
    let conflict_dir = TempDir::new()?;
    let conflict_path = conflict_dir.path().join("conflict.usda");
    let conflict_usda = r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Wall_1" (
        customData = {
            dictionary nemeton = {
                string id = "11111111-1111-4111-8111-111111111111-99999999"
                string role = "instance"
                string source = "revit"
            }
        }
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00001001"
    }
}
"#;
    fs::write(&conflict_path, conflict_usda)?;
    let before_conflict_bytes = fs::read(&conflict_path)?;

    let err = enrich_canonical_closure(
        conflict_dir.path(),
        std::slice::from_ref(&conflict_path),
        &scope,
        None,
        &registry,
    )
    .expect_err("conflicting customData.nemeton must fail closed");
    match err {
        EnrichmentError::BlockingConflicts { conflicts, .. } => {
            assert!(
                conflicts
                    .iter()
                    .any(|diag| matches!(diag, EnrichmentDiagnostic::NamespaceCollision { .. })),
                "expected NamespaceCollision diagnostic, got {conflicts:?}"
            );
        }
        other => panic!("expected BlockingConflicts, got {other:?}"),
    }
    assert_eq!(
        fs::read(&conflict_path)?,
        before_conflict_bytes,
        "conflicting layer must remain byte-identical on disk"
    );

    // Case C: non-dictionary customData.nemeton = "bad" fails closed with zero disk mutation.
    let non_dict_dir = TempDir::new()?;
    let non_dict_path = non_dict_dir.path().join("non_dict.usda");
    let non_dict_usda = r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Wall_1" (
        customData = {
            string nemeton = "bad"
        }
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00001001"
    }
}
"#;
    fs::write(&non_dict_path, non_dict_usda)?;
    let before_non_dict_bytes = fs::read(&non_dict_path)?;

    let err = enrich_canonical_closure(
        non_dict_dir.path(),
        std::slice::from_ref(&non_dict_path),
        &scope,
        None,
        &registry,
    )
    .expect_err("non-dictionary customData.nemeton must fail closed");
    assert!(matches!(
        err,
        EnrichmentError::BlockingConflicts { ref conflicts, .. }
            if conflicts.iter().any(|d| matches!(d, EnrichmentDiagnostic::NamespaceCollision { .. }))
    ));
    assert_eq!(
        fs::read(&non_dict_path)?,
        before_non_dict_bytes,
        "non-dictionary collision layer must remain byte-identical on disk"
    );

    Ok(())
}

#[test]
fn duplicate_primary_ids_fail_closed_in_single_layer_and_across_owned_layers() -> Result<()> {
    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("dup-conflict-doc");
    let conflict_template = fs::read_to_string(fixture_path(DUPLICATE_CONFLICT_FIXTURE))?;

    // Single-layer duplicate UNIQUE_ID (HOOPS CAD) and duplicate IfcGUID (RevitOmniPlugin 203).
    for (filename, creator, expected_prim_a, expected_prim_b) in [
        (
            "hoops_dup.usda",
            "hoops_cad_converter 11.3.0+synthetic",
            "/ConflictSample/Walls/Wall_Dup_A",
            "/ConflictSample/Walls/Wall_Dup_B",
        ),
        (
            "omni_dup.usda",
            "Revit 2024 via RevitOmniPlugin 203.0",
            "/ConflictSample/Doors/Door_Dup_A",
            "/ConflictSample/Doors/Door_Dup_B",
        ),
    ] {
        let dir = TempDir::new()?;
        let layer_path = dir.path().join(filename);
        let authored = conflict_template.replacen(
            "defaultPrim = \"ConflictSample\"",
            &format!(
                "customLayerData = {{\n        string creator = \"{creator}\"\n    }}\n    defaultPrim = \"ConflictSample\""
            ),
            1,
        );
        fs::write(&layer_path, &authored)?;
        let before_bytes = fs::read(&layer_path)?;

        let err = enrich_canonical_closure(
            dir.path(),
            std::slice::from_ref(&layer_path),
            &scope,
            None,
            &registry,
        )
        .expect_err("duplicate primary identity must fail closed");

        match err {
            EnrichmentError::BlockingConflicts { conflicts, .. } => {
                assert!(
                    conflicts.iter().any(|diag| matches!(
                        diag,
                        EnrichmentDiagnostic::DuplicateIdentity {
                            first_prim_path,
                            duplicate_prim_path,
                            ..
                        } if first_prim_path == expected_prim_a && duplicate_prim_path == expected_prim_b
                    )),
                    "missing expected duplicate conflict for {filename}: {conflicts:?}"
                );
            }
            other => panic!("expected BlockingConflicts for {filename}, got {other:?}"),
        }
        assert_eq!(
            fs::read(&layer_path)?,
            before_bytes,
            "duplicate conflict must leave {filename} byte-identical on disk"
        );
    }

    // Cross-layer duplicate ID in a multi-layer owned closure fails closed with zero disk mutation.
    let multi_dir = TempDir::new()?;
    let root_path = multi_dir.path().join("root.usda");
    let sub_dir = multi_dir.path().join("sub");
    fs::create_dir_all(&sub_dir)?;
    let sub_path = sub_dir.join("part.usda");

    fs::write(
        &root_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "Wall_A" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00007777"
    }
}
"#,
    )?;
    fs::write(
        &sub_path,
        r#"#usda 1.0
(
    defaultPrim = "SubRoot"
)

def Xform "SubRoot" (
    kind = "assembly"
)
{
    def Xform "Wall_B" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00007777"
    }
}
"#,
    )?;

    let before_root = fs::read(&root_path)?;
    let before_sub = fs::read(&sub_path)?;

    let err = enrich_canonical_closure(
        multi_dir.path(),
        &[root_path.clone(), sub_path.clone()],
        &scope,
        None,
        &registry,
    )
    .expect_err("cross-layer duplicate primary ID must fail closed");

    match err {
        EnrichmentError::BlockingConflicts { conflicts, .. } => {
            assert!(
                conflicts.iter().any(|diag| matches!(
                    diag,
                    EnrichmentDiagnostic::DuplicateIdentity {
                        first_layer,
                        duplicate_layer,
                        ..
                    } if first_layer == "root.usda" && duplicate_layer == "sub/part.usda"
                )),
                "expected cross-layer DuplicateIdentity diagnostic, got {conflicts:?}"
            );
        }
        other => panic!("expected BlockingConflicts, got {other:?}"),
    }
    assert_eq!(fs::read(&root_path)?, before_root);
    assert_eq!(fs::read(&sub_path)?, before_sub);

    Ok(())
}

#[test]
fn wrong_typed_primary_id_emits_unqualified_diagnostic_and_stays_generic() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = dir.path().join("typed.usda");
    fs::write(
        &layer_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    def Xform "WrongTypeWall" (
        kind = "component"
    )
    {
        custom int omni:hoops:metadata:UNIQUE_ID = 42
    }

    def Xform "ValidWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00002001"
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("wrong-type-doc");
    let outcome = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &scope,
        None,
        &registry,
    )?;

    let EnrichmentOutcome::Enriched(report) = outcome else {
        panic!("layer should match revit_hoops_cad");
    };
    assert_eq!(report.enriched_prims.len(), 1);
    assert_eq!(report.enriched_prims[0].prim_path, "/Root/ValidWall");
    assert!(
        report.unqualified_diagnostics.iter().any(|diag| matches!(
            diag,
            EnrichmentDiagnostic::UnqualifiedIdentityAttribute {
                prim_path,
                attribute,
                ..
            } if prim_path == "/Root/WrongTypeWall"
                && attribute == "omni:hoops:metadata:UNIQUE_ID"
        )),
        "expected UnqualifiedIdentityAttribute diagnostic, got {:?}",
        report.unqualified_diagnostics
    );

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 layer path"))?;
    assert_eq!(
        read_nemeton_dict(&reopened, "/Root/WrongTypeWall")?,
        None,
        "wrong-typed prim must remain generic with no synthetic ID"
    );
    assert!(read_nemeton_dict(&reopened, "/Root/ValidWall")?.is_some());
    Ok(())
}

#[test]
fn legacy_connector_returns_generic_unmatched_without_mutating_layer() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = copy_fixture_to(dir.path(), LEGACY_UNQUALIFIED_FIXTURE, "legacy.usda")?;
    let before_bytes = fs::read(&layer_path)?;

    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("legacy-doc");
    let outcome = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &scope,
        None,
        &registry,
    )?;

    assert_eq!(outcome, EnrichmentOutcome::GenericUnmatched);
    assert_eq!(
        fs::read(&layer_path)?,
        before_bytes,
        "unmatched legacy layer must remain byte-identical on disk"
    );
    Ok(())
}

#[test]
fn non_owned_external_layer_and_non_usda_format_fail_closed() -> Result<()> {
    let owned_dir = TempDir::new()?;
    let external_dir = TempDir::new()?;
    let external_layer = copy_fixture_to(external_dir.path(), HOOPS_CAD_FIXTURE, "outside.usda")?;
    let external_bytes = fs::read(&external_layer)?;

    let registry = ProfileRegistry::load_builtin()?;
    let scope = test_scope("confinement-doc");

    let err = enrich_canonical_closure(
        owned_dir.path(),
        std::slice::from_ref(&external_layer),
        &scope,
        None,
        &registry,
    )
    .expect_err("layer outside owned_root must fail closed");
    assert!(matches!(err, EnrichmentError::NonOwnedLayer { .. }));
    assert_eq!(fs::read(&external_layer)?, external_bytes);

    let binary_layer = owned_dir.path().join("model.usdc");
    fs::write(&binary_layer, b"PXR-USDC")?;
    let format_err = enrich_canonical_closure(
        owned_dir.path(),
        std::slice::from_ref(&binary_layer),
        &scope,
        None,
        &registry,
    )
    .expect_err("non-.usda layer must fail closed");
    assert!(matches!(
        format_err,
        EnrichmentError::UnsupportedLayerFormat { .. }
    ));

    Ok(())
}

#[test]
fn mid_job_profile_mutation_is_isolated_from_frozen_registry_snapshot() -> Result<()> {
    let profile_dir = TempDir::new()?;
    let profile_path = profile_dir.path().join("revit_hoops_cad.json");
    fs::write(&profile_path, HOOPS_PROFILE_JSON)?;

    let frozen = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let v1_hash = frozen
        .match_layer_creator(Some("hoops_cad_converter 11.3.0+synthetic"), None)?
        .expect("v1 profile")
        .profile_hash();

    // Mutate profile on disk to version 1.0.1 while the frozen snapshot is active.
    let v1_0_1_json = mutate_hoops_profile(|v| {
        v["profile_version"] = serde_json::json!("1.0.1");
    });
    fs::write(&profile_path, v1_0_1_json)?;

    // In-flight job using frozen snapshot still finishes with version 1.0.0 and v1_hash.
    let job_a_dir = TempDir::new()?;
    let job_a_layer = copy_fixture_to(job_a_dir.path(), HOOPS_CAD_FIXTURE, "model_a.usda")?;
    let EnrichmentOutcome::Enriched(report_a) = enrich_canonical_closure(
        job_a_dir.path(),
        std::slice::from_ref(&job_a_layer),
        &test_scope("job-a"),
        None,
        &frozen,
    )?
    else {
        panic!("frozen registry must enrich job A");
    };
    assert_eq!(report_a.profile_version, "1.0.0");
    assert_eq!(report_a.profile_hash, v1_hash);

    // Next job loading a fresh registry picks up version 1.0.1 with a distinct hash.
    let refreshed = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let job_b_dir = TempDir::new()?;
    let job_b_layer = copy_fixture_to(job_b_dir.path(), HOOPS_CAD_FIXTURE, "model_b.usda")?;
    let EnrichmentOutcome::Enriched(report_b) = enrich_canonical_closure(
        job_b_dir.path(),
        std::slice::from_ref(&job_b_layer),
        &test_scope("job-b"),
        None,
        &refreshed,
    )?
    else {
        panic!("refreshed registry must enrich job B");
    };
    assert_eq!(report_b.profile_version, "1.0.1");
    assert_ne!(report_b.profile_hash, v1_hash);

    Ok(())
}

#[test]
fn re_enrichment_is_idempotent_and_leaves_already_enriched_layer_byte_identical() -> Result<()> {
    let registry = ProfileRegistry::load_builtin()?;

    for (fixture, scope_id, expected_count) in [
        (HOOPS_CAD_FIXTURE, "idempotent-hoops", 8usize),
        (OMNI_PLUGIN_V1_FIXTURE, "idempotent-omni", 6usize),
    ] {
        let dir = TempDir::new()?;
        let layer_path = copy_fixture_to(dir.path(), fixture, "model.usda")?;
        let scope = test_scope(scope_id);

        let EnrichmentOutcome::Enriched(first) = enrich_canonical_closure(
            dir.path(),
            std::slice::from_ref(&layer_path),
            &scope,
            None,
            &registry,
        )?
        else {
            panic!("first run on {fixture} must enrich");
        };
        assert_eq!(first.enriched_prims.len(), expected_count);
        assert_eq!(first.already_enriched_count, 0);
        let bytes_after_first = fs::read(&layer_path)?;

        let EnrichmentOutcome::Enriched(second) = enrich_canonical_closure(
            dir.path(),
            std::slice::from_ref(&layer_path),
            &scope,
            None,
            &registry,
        )?
        else {
            panic!("second run on {fixture} must succeed idempotently");
        };
        assert_eq!(second.enriched_prims.len(), expected_count);
        assert_eq!(second.already_enriched_count, expected_count);
        assert!(second.enriched_prims.iter().all(|rec| rec.already_enriched));
        assert!(second.unqualified_diagnostics.is_empty());
        assert_eq!(
            fs::read(&layer_path)?,
            bytes_after_first,
            "idempotent re-enrichment of {fixture} must leave file byte-identical"
        );
    }

    Ok(())
}

#[test]
fn profile_with_engineering_identity_disabled_returns_generic_unmatched_without_mutating_layer()
-> Result<()> {
    let profile_dir = TempDir::new()?;
    let disabled_profile = mutate_hoops_profile(|v| {
        v["capabilities"]["engineering_identity"] = serde_json::json!(false);
    });
    fs::write(
        profile_dir.path().join("revit_hoops_cad.json"),
        disabled_profile,
    )?;

    let registry = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let matched = registry
        .match_layer_creator(Some("hoops_cad_converter 11.3.0+synthetic"), None)?
        .expect("profile selector should still match creator");
    assert!(
        !matched.supports_engineering_identity(),
        "disabled profile must report supports_engineering_identity() == false"
    );

    let work_dir = TempDir::new()?;
    let layer_path = copy_fixture_to(work_dir.path(), HOOPS_CAD_FIXTURE, "model.usda")?;
    let before_bytes = fs::read(&layer_path)?;

    let outcome = enrich_canonical_closure(
        work_dir.path(),
        std::slice::from_ref(&layer_path),
        &test_scope("disabled-identity-doc"),
        None,
        &registry,
    )?;

    assert_eq!(outcome, EnrichmentOutcome::GenericUnmatched);
    assert_eq!(
        fs::read(&layer_path)?,
        before_bytes,
        "layer must remain byte-identical when capabilities.engineering_identity is false"
    );

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 layer path"))?;
    assert_eq!(
        read_nemeton_dict(&reopened, "/SampleBuilding/SiteRoot/BuildingRoot/Level_01")?,
        None
    );
    assert_eq!(
        read_nemeton_dict(
            &reopened,
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Walls/BasicWall/Wall_Ext_200mm_1"
        )?,
        None
    );
    Ok(())
}

#[test]
fn mixed_profile_closure_fails_closed_even_when_one_profile_disables_engineering_identity()
-> Result<()> {
    let profile_dir = TempDir::new()?;
    let disabled_hoops = mutate_hoops_profile(|v| {
        v["capabilities"]["engineering_identity"] = serde_json::json!(false);
    });
    fs::write(
        profile_dir.path().join("revit_hoops_cad.json"),
        disabled_hoops,
    )?;
    fs::write(
        profile_dir.path().join("revit_omni_plugin_203.json"),
        OMNI_PROFILE_JSON,
    )?;

    let registry = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let work_dir = TempDir::new()?;
    let hoops_layer = copy_fixture_to(work_dir.path(), HOOPS_CAD_FIXTURE, "hoops.usda")?;
    let omni_layer = copy_fixture_to(work_dir.path(), OMNI_PLUGIN_V1_FIXTURE, "omni.usda")?;
    let before_hoops = fs::read(&hoops_layer)?;
    let before_omni = fs::read(&omni_layer)?;

    let err = enrich_canonical_closure(
        work_dir.path(),
        &[hoops_layer.clone(), omni_layer.clone()],
        &test_scope("mixed-capability-doc"),
        None,
        &registry,
    )
    .expect_err("mixed-profile closure must fail closed before capability opt-out");

    assert!(
        matches!(
            err,
            EnrichmentError::MixedProfileLayers {
                ref first_profile,
                ref conflicting_profile,
                ref layer,
            } if first_profile == "revit_hoops_cad"
                && conflicting_profile == "revit_omni_plugin_203"
                && layer == "omni.usda"
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&hoops_layer)?, before_hoops);
    assert_eq!(fs::read(&omni_layer)?, before_omni);
    Ok(())
}

#[test]
fn mixed_profile_closure_fails_closed_with_zero_disk_mutation() -> Result<()> {
    let registry = ProfileRegistry::load_builtin()?;
    let work_dir = TempDir::new()?;
    let hoops_layer = copy_fixture_to(work_dir.path(), HOOPS_CAD_FIXTURE, "hoops.usda")?;
    let omni_layer = copy_fixture_to(work_dir.path(), OMNI_PLUGIN_V1_FIXTURE, "omni.usda")?;
    let before_hoops = fs::read(&hoops_layer)?;
    let before_omni = fs::read(&omni_layer)?;

    let err = enrich_canonical_closure(
        work_dir.path(),
        &[hoops_layer.clone(), omni_layer.clone()],
        &test_scope("mixed-builtin-doc"),
        None,
        &registry,
    )
    .expect_err("closure matching two distinct profiles must fail closed");

    assert!(
        matches!(
            err,
            EnrichmentError::MixedProfileLayers {
                ref first_profile,
                ref conflicting_profile,
                ref layer,
            } if first_profile == "revit_hoops_cad"
                && conflicting_profile == "revit_omni_plugin_203"
                && layer == "omni.usda"
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&hoops_layer)?, before_hoops);
    assert_eq!(fs::read(&omni_layer)?, before_omni);
    Ok(())
}

#[test]
fn ambiguous_profile_match_fails_closed() -> Result<()> {
    let profile_dir = TempDir::new()?;
    fs::write(
        profile_dir.path().join("revit_hoops_cad.json"),
        HOOPS_PROFILE_JSON,
    )?;
    let alt_hoops = mutate_hoops_profile(|v| {
        v["profile_id"] = serde_json::json!("revit_hoops_cad_alt");
    });
    fs::write(
        profile_dir.path().join("revit_hoops_cad_alt.json"),
        alt_hoops,
    )?;

    let registry = ProfileRegistry::load_from_directory(profile_dir.path())?;
    let match_err = registry
        .match_layer_creator(Some("hoops_cad_converter 11.3.0+synthetic"), None)
        .expect_err("multiple profiles matching one creator must fail closed");
    assert!(
        matches!(
            match_err,
            ProfileRegistryError::AmbiguousProfileMatch {
                ref matched_profiles,
                ..
            } if matched_profiles.len() == 2
                && matched_profiles.iter().any(|id| id == "revit_hoops_cad")
                && matched_profiles.iter().any(|id| id == "revit_hoops_cad_alt")
        ),
        "unexpected match error: {match_err:?}"
    );

    let work_dir = TempDir::new()?;
    let layer_path = copy_fixture_to(work_dir.path(), HOOPS_CAD_FIXTURE, "model.usda")?;
    let before_bytes = fs::read(&layer_path)?;
    let enrich_err = enrich_canonical_closure(
        work_dir.path(),
        std::slice::from_ref(&layer_path),
        &test_scope("ambiguous-doc"),
        None,
        &registry,
    )
    .expect_err("ambiguous profile match must block enrichment");
    assert!(
        matches!(
            enrich_err,
            EnrichmentError::ProfileRegistry(ProfileRegistryError::AmbiguousProfileMatch { .. })
        ),
        "unexpected enrichment error: {enrich_err:?}"
    );
    assert_eq!(fs::read(&layer_path)?, before_bytes);
    Ok(())
}

#[test]
fn abstract_class_subtree_excludes_concrete_def_descendants() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = dir.path().join("class_subtree.usda");
    fs::write(
        &layer_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    class Xform "TemplateClass"
    {
        def Xform "AbstractWall" (
            kind = "component"
        )
        {
            custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00003001"
        }
    }

    def Xform "RealWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00003002"
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let outcome = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &test_scope("class-subtree-doc"),
        None,
        &registry,
    )?;

    let EnrichmentOutcome::Enriched(report) = outcome else {
        panic!("layer should match revit_hoops_cad");
    };
    assert_eq!(report.enriched_prims.len(), 1);
    assert_eq!(report.enriched_prims[0].prim_path, "/Root/RealWall");

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 layer path"))?;
    assert!(read_nemeton_dict(&reopened, "/Root/RealWall")?.is_some());
    assert_eq!(
        read_nemeton_dict(&reopened, "/Root/TemplateClass")?,
        None,
        "abstract class prim must not be enriched"
    );
    assert_eq!(
        read_nemeton_dict(&reopened, "/Root/TemplateClass/AbstractWall")?,
        None,
        "concrete def descendant inside abstract class subtree must stay generic"
    );
    Ok(())
}

#[test]
fn variant_selection_paths_respect_class_and_prototype_exclusions() -> Result<()> {
    let dir = TempDir::new()?;
    let layer_path = dir.path().join("variant_exclusions.usda");
    fs::write(
        &layer_path,
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Root"
)

def Xform "Root" (
    kind = "assembly"
)
{
    class Xform "TemplateClass" (
        prepend variantSets = "lod"
    )
    {
        variantSet "lod" = {
            "high" {
                def Xform "ClassVariantWall" (
                    kind = "component"
                )
                {
                    custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00004001"
                }
            }
        }
    }

    def Scope "Prototypes" (
        prepend variantSets = "lod"
    )
    {
        variantSet "lod" = {
            "high" {
                def Xform "ProtoVariantWall" (
                    kind = "component"
                )
                {
                    custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00004002"
                }
            }
        }
    }

    def Xform "SharedProto" (
        prepend variantSets = "lod"
    )
    {
        variantSet "lod" = {
            "high" {
                def Xform "InstancedVariantWall" (
                    kind = "component"
                )
                {
                    custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00004003"
                }
            }
        }
    }

    def Xform "InstanceHolder" (
        instanceable = true
        prepend references = </Root/SharedProto>
    )
    {
    }

    def Xform "RealWall" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "11111111-1111-4111-8111-111111111111-00004004"
    }
}
"#,
    )?;

    let registry = ProfileRegistry::load_builtin()?;
    let EnrichmentOutcome::Enriched(report) = enrich_canonical_closure(
        dir.path(),
        std::slice::from_ref(&layer_path),
        &test_scope("variant-exclusions-doc"),
        None,
        &registry,
    )?
    else {
        panic!("layer must match revit_hoops_cad");
    };

    assert_eq!(report.enriched_prims.len(), 1);
    assert_eq!(report.enriched_prims[0].prim_path, "/Root/RealWall");

    let reopened = Layer::open(layer_path.to_str().expect("UTF-8 layer path"))?;
    assert!(read_nemeton_dict(&reopened, "/Root/RealWall")?.is_some());
    for excluded_path in [
        "/Root/TemplateClass{lod=high}ClassVariantWall",
        "/Root/Prototypes{lod=high}ProtoVariantWall",
        "/Root/SharedProto{lod=high}InstancedVariantWall",
    ] {
        assert_eq!(
            read_nemeton_dict(&reopened, excluded_path)?,
            None,
            "variant-selection prim {excluded_path} under class/prototype exclusion must not be enriched"
        );
    }
    Ok(())
}
