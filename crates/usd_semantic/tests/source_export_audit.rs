//! Characterization tests for observed Revit-to-USD source export schemas,
//! identity uniqueness/persistence invariants, collision handling, and legacy
//! generic fallback behavior.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use openusd::sdf::Layer;
use openusd::sdf::Path;
use openusd::sdf::SpecType;
use openusd::usd::PrimPredicate;
use openusd::usd::Stage;
use openusd::vt::Value;
use usd_model::CanonicalValue;
use usd_model::EntityKey;
use usd_model::IdentitySource;
use usd_model::SemanticSnapshot;
use usd_model::SnapshotSource;
use usd_semantic::IdentityConfig;
use usd_semantic::SemanticConfig;
use usd_semantic::SemanticExtractor;

const HOOPS_CAD_FIXTURE: &str = "source_export_audit/revit_hoops_cad_sample.usda";
const OMNI_PLUGIN_V1_FIXTURE: &str = "source_export_audit/revit_omni_plugin_203_v1.usda";
const OMNI_PLUGIN_V2_FIXTURE: &str = "source_export_audit/revit_omni_plugin_203_v2.usda";
const DUPLICATE_CONFLICT_FIXTURE: &str = "source_export_audit/revit_duplicate_id_conflict.usda";
const LEGACY_UNQUALIFIED_FIXTURE: &str =
    "source_export_audit/revit_legacy_connector_unqualified.usda";

const ALL_FIXTURES: [&str; 5] = [
    HOOPS_CAD_FIXTURE,
    OMNI_PLUGIN_V1_FIXTURE,
    OMNI_PLUGIN_V2_FIXTURE,
    DUPLICATE_CONFLICT_FIXTURE,
    LEGACY_UNQUALIFIED_FIXTURE,
];

fn fixture_path(relative: &str) -> PathBuf {
    usd_support::resolve_crate_fixture_path(env!("CARGO_MANIFEST_DIR"), relative)
}

fn fixture_path_str(relative: &str) -> String {
    fixture_path(relative)
        .to_str()
        .expect("fixture path should be valid UTF-8")
        .to_owned()
}

fn open_stage(relative: &str) -> Result<Stage> {
    let path = fixture_path_str(relative);
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&path)?;
    Ok(stage)
}

fn open_layer(relative: &str) -> Result<Layer> {
    let path = fixture_path_str(relative);
    let layer = Layer::open(&path)?;
    Ok(layer)
}

fn working_source(session: &str, revision: u64) -> SnapshotSource {
    SnapshotSource::Working {
        session: session.to_owned(),
        live_revision: revision,
    }
}

fn hoops_cad_config() -> SemanticConfig {
    SemanticConfig {
        family_property: Some("omni:hoops:metadata:Other:tn__FamilyName_mA".to_owned()),
        type_id_property: Some(
            "omni:hoops:metadata:tn__IFCParameters_mD:tn__TypeIfcGUID_lB".to_owned(),
        ),
        identity: IdentityConfig {
            revit_unique_id_candidates: vec!["omni:hoops:metadata:UNIQUE_ID".to_owned()],
            ifc_guid_candidates: vec![
                "omni:hoops:metadata:tn__IFCParameters_mD:IfcGUID".to_owned(),
            ],
            allow_prim_path_fallback: true,
            allow_synthetic_fallback: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn omni_plugin_203_config() -> SemanticConfig {
    let mut config = SemanticConfig::for_nvidia_revit_connector();
    config.type_id_property = Some("BIM:Type:tn__TypeIfcGUID_lB".to_owned());
    config.identity = IdentityConfig {
        ifc_guid_candidates: vec!["BIM:Instance:IfcGUID".to_owned()],
        allow_prim_path_fallback: true,
        allow_synthetic_fallback: false,
        ..Default::default()
    };
    config
}

fn layer_creator(layer: &Layer) -> Result<Option<String>> {
    let Some(value) = layer
        .data()
        .try_field(&Path::abs_root(), "customLayerData")?
    else {
        return Ok(None);
    };
    let Value::Dictionary(dict) = value.as_ref() else {
        return Ok(None);
    };
    Ok(match dict.get("creator") {
        Some(Value::String(creator)) => Some(creator.clone()),
        _ => None,
    })
}

fn direct_mesh_children_by_parent(layer: &Layer) -> Result<BTreeMap<String, usize>> {
    let data = layer.data();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for spec_path in data.spec_paths() {
        if data.spec_type(&spec_path) != Some(SpecType::Prim) {
            continue;
        }
        let is_mesh = match data.try_field(&spec_path, "typeName")? {
            Some(value) => {
                matches!(value.as_ref(), Value::Token(token) if token.as_str() == "Mesh")
            }
            None => false,
        };
        if !is_mesh {
            continue;
        }
        if let Some((parent, _)) = spec_path.as_str().rsplit_once('/') {
            *counts.entry(parent.to_owned()).or_default() += 1;
        }
    }
    Ok(counts)
}

#[derive(Debug, PartialEq, Eq)]
struct IdentityCollision {
    key: EntityKey,
    prim_paths: Vec<String>,
}

#[derive(Debug)]
enum IdentityResolution {
    Unique(BTreeMap<EntityKey, (String, IdentitySource)>),
    Conflicts(Vec<IdentityCollision>),
}

impl IdentityResolution {
    fn expect_unique(self, context: &str) -> BTreeMap<EntityKey, (String, IdentitySource)> {
        match self {
            Self::Unique(resolved) => resolved,
            Self::Conflicts(collisions) => {
                panic!("{context}: unexpected collisions {collisions:?}")
            }
        }
    }

    fn expect_conflicts(self, context: &str) -> Vec<IdentityCollision> {
        match self {
            Self::Conflicts(collisions) => collisions,
            Self::Unique(_) => panic!("{context}: expected duplicate-key conflicts"),
        }
    }
}

/// Resolves every prim's identity and fails closed by returning all keys that
/// collide across two or more distinct prim paths.
fn resolve_identities_fail_closed(
    stage: &Stage,
    identity_config: &IdentityConfig,
) -> Result<IdentityResolution> {
    let mut paths = Vec::new();
    stage.traverse(PrimPredicate::DEFAULT, |path| paths.push(path.clone()))?;

    let mut grouped: BTreeMap<EntityKey, Vec<(String, IdentitySource)>> = BTreeMap::new();
    for path in paths {
        let (key, source) = usd_semantic::resolve_identity(stage, &path, identity_config)?;
        grouped
            .entry(key)
            .or_default()
            .push((path.as_str().to_owned(), source));
    }

    let mut collisions = Vec::new();
    let mut resolved = BTreeMap::new();
    for (key, entries) in grouped {
        if entries.len() > 1 {
            let prim_paths = entries.into_iter().map(|(path, _)| path).collect();
            collisions.push(IdentityCollision { key, prim_paths });
        } else if let Some(entry) = entries.into_iter().next() {
            resolved.insert(key, entry);
        }
    }

    if collisions.is_empty() {
        Ok(IdentityResolution::Unique(resolved))
    } else {
        Ok(IdentityResolution::Conflicts(collisions))
    }
}

fn text_property<'a>(
    snapshot: &'a SemanticSnapshot,
    key: &EntityKey,
    name: &str,
) -> Option<&'a str> {
    let entity = snapshot.entities.get(key)?;
    entity
        .properties
        .iter()
        .find(|property| property.name == name)
        .and_then(|property| match &property.value {
            CanonicalValue::Text(value) => Some(value.as_str()),
            _ => None,
        })
}

#[test]
fn all_source_export_audit_fixtures_open_as_layers_and_stages() -> Result<()> {
    let expected_creators: BTreeMap<&str, Option<&str>> = BTreeMap::from([
        (
            HOOPS_CAD_FIXTURE,
            Some("hoops_cad_converter 11.3.0+synthetic"),
        ),
        (
            OMNI_PLUGIN_V1_FIXTURE,
            Some("Revit 2024 via RevitOmniPlugin 203.0"),
        ),
        (
            OMNI_PLUGIN_V2_FIXTURE,
            Some("Revit 2024 via RevitOmniPlugin 203.0"),
        ),
        (DUPLICATE_CONFLICT_FIXTURE, None),
        (LEGACY_UNQUALIFIED_FIXTURE, None),
    ]);

    for fixture in ALL_FIXTURES {
        let layer = open_layer(fixture)?;
        let stage = open_stage(fixture)?;
        let mut prim_count = 0usize;
        stage.traverse(PrimPredicate::DEFAULT, |_| prim_count += 1)?;

        assert!(
            prim_count > 0,
            "fixture {fixture} should contain at least one composed prim"
        );
        assert_eq!(
            layer_creator(&layer)?.as_deref(),
            expected_creators[fixture],
            "unexpected customLayerData.creator metadata in {fixture}"
        );
    }

    Ok(())
}

#[test]
fn hoops_cad_schema_resolves_unique_ids_and_detects_ifc_guid_collision() -> Result<()> {
    let layer = open_layer(HOOPS_CAD_FIXTURE)?;
    let stage = open_stage(HOOPS_CAD_FIXTURE)?;
    let config = hoops_cad_config();

    let unique_resolution = resolve_identities_fail_closed(&stage, &config.identity)?
        .expect_unique("UNIQUE_ID resolution should succeed without collisions");
    let unique_bim_paths: BTreeSet<String> = unique_resolution
        .values()
        .filter(|(_, source)| *source == IdentitySource::RevitUniqueId)
        .map(|(path, _)| path.clone())
        .collect();
    assert_eq!(
        unique_bim_paths.len(),
        8,
        "all 8 HOOPS CAD elements (Level + 7 descendants) must resolve via UNIQUE_ID"
    );

    let snapshot = SemanticExtractor::new(config).extract(&stage, working_source("hoops", 1))?;
    let mesh_counts = direct_mesh_children_by_parent(&layer)?;

    // Nested Level parent carries UNIQUE_ID with 0 direct Mesh children while
    // enclosing descendant UNIQUE_ID elements.
    let level_key = EntityKey::from("revit:11111111-1111-4111-8111-111111111111-00000101");
    let level = snapshot
        .entities
        .get(&level_key)
        .expect("Level_01 entity should resolve by UNIQUE_ID");
    assert_eq!(level.identity_source, IdentitySource::RevitUniqueId);
    assert_eq!(
        mesh_counts.get(&level.prim_path).copied().unwrap_or(0),
        0,
        "Level_01 must have 0 direct Mesh children"
    );
    let nested_children = unique_bim_paths
        .iter()
        .filter(|path| path.starts_with(&format!("{}/", level.prim_path)))
        .count();
    assert_eq!(
        nested_children, 7,
        "all 7 building elements should be nested beneath the Level UNIQUE_ID parent"
    );

    // Multi-mesh instances bind identity to the instance Xform while child
    // Mesh specs remain technical PrimPath records.
    let floor_key = EntityKey::from("revit:11111111-1111-4111-8111-111111111111-00020001");
    let floor = snapshot
        .entities
        .get(&floor_key)
        .expect("multi-mesh floor should resolve by UNIQUE_ID");
    assert_eq!(
        mesh_counts.get(&floor.prim_path).copied().unwrap_or(0),
        2,
        "floor instance must own 2 direct Mesh children"
    );
    let floor_top_mesh_key = EntityKey::from(format!("{}/Mesh_Top", floor.prim_path));
    assert_eq!(
        snapshot
            .entities
            .get(&floor_top_mesh_key)
            .expect("child Mesh_Top technical spec")
            .identity_source,
        IdentitySource::PrimPath,
        "child mesh under an identified instance must remain a technical PrimPath spec"
    );

    let door_key = EntityKey::from("revit:11111111-1111-4111-8111-111111111111-00030001");
    let door = snapshot
        .entities
        .get(&door_key)
        .expect("loadable multi-mesh door should resolve by UNIQUE_ID");
    assert_eq!(
        mesh_counts.get(&door.prim_path).copied().unwrap_or(0),
        2,
        "door instance must own 2 direct Mesh children"
    );

    // Non-geometric Generic Model (0 direct and 0 descendant meshes) keeps its
    // engineering identity intact.
    let marker_key = EntityKey::from("revit:11111111-1111-4111-8111-111111111111-00040001");
    let marker = snapshot
        .entities
        .get(&marker_key)
        .expect("non-geometric generic model should resolve by UNIQUE_ID");
    let marker_prefix = format!("{}/", marker.prim_path);
    assert!(
        !mesh_counts
            .keys()
            .any(|parent| parent == &marker.prim_path || parent.starts_with(&marker_prefix)),
        "non-geometric marker must have zero direct or descendant Mesh prims"
    );

    // Shared TypeIfcGUID groups distinct system-family walls without USD
    // prototypes or instancing.
    let wall_1 = snapshot
        .entities
        .get(&EntityKey::from(
            "revit:11111111-1111-4111-8111-111111111111-00010001",
        ))
        .expect("first wall entity");
    let wall_2 = snapshot
        .entities
        .get(&EntityKey::from(
            "revit:11111111-1111-4111-8111-111111111111-00010002",
        ))
        .expect("second wall entity");
    assert_eq!(
        wall_1.semantic.type_id.as_deref(),
        Some("0000HoopsTypeWall20001"),
        "wall instances should expose the shared TypeIfcGUID"
    );
    assert_eq!(
        wall_1.semantic.type_id, wall_2.semantic.type_id,
        "distinct wall instances of one Revit type must share TypeIfcGUID without USD prototypes"
    );
    assert_eq!(wall_1.semantic.family.as_deref(), Some("Basic Wall"));

    // Probing IfcGUID alone reproduces the real MEP collision while UNIQUE_ID
    // kept Pipe_Run_A and Pipe_Run_B cleanly separated above.
    let ifc_only_identity = IdentityConfig {
        ifc_guid_candidates: vec!["omni:hoops:metadata:tn__IFCParameters_mD:IfcGUID".to_owned()],
        allow_prim_path_fallback: true,
        allow_synthetic_fallback: false,
        ..Default::default()
    };
    let collisions = resolve_identities_fail_closed(&stage, &ifc_only_identity)?
        .expect_conflicts("probing HOOPS IfcGUID alone must detect the duplicate pipe pair");
    assert_eq!(
        collisions.len(),
        1,
        "exactly one duplicate IfcGUID collision pair is expected in the HOOPS fixture"
    );
    assert_eq!(
        collisions[0].key,
        EntityKey::from("ifc:0000HoopsPipeDup000001")
    );
    assert_eq!(
        collisions[0].prim_paths,
        vec![
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Pipes/PipeTypes/Pipe_Run_A",
            "/SampleBuilding/SiteRoot/BuildingRoot/Level_01/Pipes/PipeTypes/Pipe_Run_B",
        ]
    );

    Ok(())
}

#[test]
fn revit_omni_plugin_203_persists_identities_across_exports_and_separates_prototypes() -> Result<()>
{
    let layer_v1 = open_layer(OMNI_PLUGIN_V1_FIXTURE)?;
    let layer_v2 = open_layer(OMNI_PLUGIN_V2_FIXTURE)?;
    let stage_v1 = open_stage(OMNI_PLUGIN_V1_FIXTURE)?;
    let stage_v2 = open_stage(OMNI_PLUGIN_V2_FIXTURE)?;
    let config = omni_plugin_203_config();

    let resolved_v1 = resolve_identities_fail_closed(&stage_v1, &config.identity)?
        .expect_unique("V1 IfcGUID resolution should be collision-free");
    let resolved_v2 = resolve_identities_fail_closed(&stage_v2, &config.identity)?
        .expect_unique("V2 IfcGUID resolution should be collision-free");

    let bim_v1: BTreeMap<EntityKey, String> = resolved_v1
        .into_iter()
        .filter(|(_, (_, source))| *source == IdentitySource::IfcGuid)
        .map(|(key, (path, _))| (key, path))
        .collect();
    let bim_v2: BTreeMap<EntityKey, String> = resolved_v2
        .into_iter()
        .filter(|(_, (_, source))| *source == IdentitySource::IfcGuid)
        .map(|(key, (path, _))| (key, path))
        .collect();

    assert_eq!(bim_v1.len(), 6, "V1 should contain 6 unique BIM instances");
    assert_eq!(bim_v2.len(), 8, "V2 should contain 8 unique BIM instances");

    let extractor = SemanticExtractor::new(config);
    let snap_v1 = extractor.extract(&stage_v1, working_source("omni-v1", 1))?;
    let snap_v2 = extractor.extract(&stage_v2, working_source("omni-v2", 2))?;

    // Every surviving V1 instance retains identical IfcGUID, ElementId,
    // TypeIfcGUID, and prim path in V2.
    for (key, path_v1) in &bim_v1 {
        assert_eq!(
            bim_v2.get(key),
            Some(path_v1),
            "surviving element {key:?} must persist across V1 -> V2"
        );
        let entity_v1 = snap_v1.entities.get(key).expect("V1 entity");
        let entity_v2 = snap_v2.entities.get(key).expect("V2 entity");
        assert_eq!(
            entity_v1.semantic.bim.element_id, entity_v2.semantic.bim.element_id,
            "ElementId display attribute must remain consistent for {key:?}"
        );
        assert_eq!(
            entity_v1.semantic.type_id, entity_v2.semantic.type_id,
            "BIM:Type:tn__TypeIfcGUID_lB must persist for {key:?}"
        );
    }

    // Surviving wall Elem_1001 and floor Elem_2001 carry real property/geometry
    // edits across V1 -> V2 without changing identity.
    let edited_wall_key = EntityKey::from("ifc:1000OmniWall0000000001");
    assert_eq!(
        text_property(&snap_v1, &edited_wall_key, "BIM:Instance:Length"),
        Some("9000")
    );
    assert_eq!(
        text_property(&snap_v2, &edited_wall_key, "BIM:Instance:Length"),
        Some("8200")
    );
    assert_ne!(
        snap_v1.entities[&edited_wall_key].metadata_hash,
        snap_v2.entities[&edited_wall_key].metadata_hash,
        "editing wall length must update metadata_hash while preserving identity"
    );

    let edited_floor_key = EntityKey::from("ifc:1000OmniFloor000000001");
    assert_eq!(
        text_property(&snap_v1, &edited_floor_key, "BIM:Instance:Area"),
        Some("57 m2")
    );
    assert_eq!(
        text_property(&snap_v2, &edited_floor_key, "BIM:Instance:Area"),
        Some("52 m2")
    );
    let floor_meshes = direct_mesh_children_by_parent(&layer_v1)?;
    assert_eq!(
        floor_meshes
            .get(&snap_v1.entities[&edited_floor_key].prim_path)
            .copied()
            .unwrap_or(0),
        2,
        "multi-mesh floor slab must own 2 direct Mesh children"
    );

    // Newly added V2 wall and instanced door appear cleanly and share existing
    // Revit TypeIfcGUID values.
    let added_wall_key = EntityKey::from("ifc:1000OmniWall0000000003");
    let added_door_key = EntityKey::from("ifc:1000OmniDoor0000000003");
    assert!(!bim_v1.contains_key(&added_wall_key));
    assert!(!bim_v1.contains_key(&added_door_key));
    assert_eq!(
        snap_v2.entities[&added_wall_key]
            .semantic
            .type_id
            .as_deref(),
        Some("1000OmniTypeWall000001")
    );
    assert_eq!(
        snap_v2.entities[&added_door_key]
            .semantic
            .type_id
            .as_deref(),
        Some("1000OmniTypeDoor000001")
    );

    // USD instanceable prototypes are distinct from Revit types:
    // 1) System-family walls share one TypeIfcGUID without being instanceable.
    // 2) Prototype subtrees contain zero BIM:* attributes and stay PrimPath specs.
    let wall_spec_path = openusd::sdf::path(&snap_v2.entities[&added_wall_key].prim_path)?;
    assert!(
        layer_v2
            .data()
            .try_field(&wall_spec_path, "instanceable")?
            .is_none(),
        "system-family wall shares a Revit type without USD instanceable"
    );
    let door_spec_path = openusd::sdf::path(&snap_v2.entities[&added_door_key].prim_path)?;
    assert!(
        matches!(
            layer_v2
                .data()
                .try_field(&door_spec_path, "instanceable")?
                .as_deref(),
            Some(Value::Bool(true))
        ),
        "loadable door instance should be USD instanceable"
    );
    let prototype_key =
        EntityKey::from("/SampleProject/Prototypes/Doors/SingleFlush/Door915x2134mm_0/Instance");
    let prototype_entity = snap_v2
        .entities
        .get(&prototype_key)
        .expect("door prototype prim should remain a technical PrimPath spec");
    assert_eq!(prototype_entity.identity_source, IdentitySource::PrimPath);
    assert!(
        prototype_entity
            .properties
            .iter()
            .all(|property| !property.name.starts_with("BIM:")),
        "USD prototype prims carry geometry only and must not hold BIM type identity"
    );

    Ok(())
}

#[test]
fn duplicate_primary_identity_conflict_fails_closed() -> Result<()> {
    let stage = open_stage(DUPLICATE_CONFLICT_FIXTURE)?;

    let hoops_identity = IdentityConfig {
        revit_unique_id_candidates: vec!["omni:hoops:metadata:UNIQUE_ID".to_owned()],
        allow_prim_path_fallback: true,
        allow_synthetic_fallback: false,
        ..Default::default()
    };
    let unique_collisions = resolve_identities_fail_closed(&stage, &hoops_identity)?
        .expect_conflicts("duplicate UNIQUE_ID must fail closed instead of merging");
    assert_eq!(unique_collisions.len(), 1);
    assert_eq!(
        unique_collisions[0].key,
        EntityKey::from("revit:99999999-9999-4999-8999-999999999999-00090001")
    );
    assert_eq!(
        unique_collisions[0].prim_paths,
        vec![
            "/ConflictSample/Walls/Wall_Dup_A",
            "/ConflictSample/Walls/Wall_Dup_B",
        ]
    );

    let ifc_identity = IdentityConfig {
        ifc_guid_candidates: vec!["BIM:Instance:IfcGUID".to_owned()],
        allow_prim_path_fallback: true,
        allow_synthetic_fallback: false,
        ..Default::default()
    };
    let ifc_collisions = resolve_identities_fail_closed(&stage, &ifc_identity)?
        .expect_conflicts("duplicate BIM:Instance:IfcGUID must fail closed instead of merging");
    assert_eq!(ifc_collisions.len(), 1);
    assert_eq!(
        ifc_collisions[0].key,
        EntityKey::from("ifc:9000ConflictDupGuid001")
    );
    assert_eq!(
        ifc_collisions[0].prim_paths,
        vec![
            "/ConflictSample/Doors/Door_Dup_A",
            "/ConflictSample/Doors/Door_Dup_B",
        ]
    );

    Ok(())
}

#[test]
fn legacy_connector_unqualified_export_falls_back_to_prim_path_only() -> Result<()> {
    let layer = open_layer(LEGACY_UNQUALIFIED_FIXTURE)?;
    let stage = open_stage(LEGACY_UNQUALIFIED_FIXTURE)?;

    for config in [
        SemanticConfig::default(),
        hoops_cad_config(),
        omni_plugin_203_config(),
    ] {
        let resolved = resolve_identities_fail_closed(&stage, &config.identity)?
            .expect_unique("legacy generic fallback should have unique prim paths");
        assert!(
            !resolved.is_empty(),
            "legacy stage must produce technical PrimPath entities"
        );
        for (key, (prim_path, source)) in &resolved {
            assert_eq!(
                *source,
                IdentitySource::PrimPath,
                "unqualified legacy prim {prim_path} must stay PrimPath, never fabricate a persistent ID"
            );
            assert_eq!(
                key.as_str(),
                prim_path.as_str(),
                "generic PrimPath key must equal the authored prim path"
            );
        }

        let snapshot =
            SemanticExtractor::new(config).extract(&stage, working_source("legacy", 1))?;
        let wall_key = EntityKey::from(
            "/World/LegacyProject/Geometry/Walls/BasicWall/Generic_200mm/Walls_150637",
        );
        let wall = snapshot
            .entities
            .get(&wall_key)
            .expect("legacy wall prim should exist under PrimPath key");
        assert_eq!(wall.identity_source, IdentitySource::PrimPath);
        assert_eq!(
            wall.semantic.bim.element_id, None,
            "numeric prim-name suffix must never be promoted to BIM ElementId"
        );
    }

    // Existing non-identity customData authored by the legacy connector stays intact.
    let mesh_path = openusd::sdf::path(
        "/World/LegacyProject/Geometry/Walls/BasicWall/Generic_200mm/Walls_150637/DefaultWall_25",
    )?;
    let custom_data = layer
        .data()
        .try_field(&mesh_path, "customData")?
        .expect("legacy mesh should preserve authored Revit customData");
    let Value::Dictionary(dict) = custom_data.as_ref() else {
        panic!("customData on legacy mesh should be a dictionary");
    };
    assert!(
        dict.contains_key("Revit"),
        "unrelated Revit.materialClass customData must remain preserved"
    );

    Ok(())
}

#[test]
fn audit_fixtures_use_only_sanitized_synthetic_placeholders_and_offline_paths() -> Result<()> {
    let allowed_unique_prefixes = ["11111111-", "22222222-", "99999999-"];
    let allowed_guid_prefixes = ["0000Hoops", "1000Omni", "9000Conflict", "9000Clean"];
    let forbidden_path_fragments = [
        "c:/users/",
        "c:\\users\\",
        "/users/",
        "/home/",
        "http://",
        "https://",
    ];

    for fixture in ALL_FIXTURES {
        let raw = fs::read_to_string(fixture_path(fixture))?;
        let lowered = raw.to_ascii_lowercase();
        for forbidden in forbidden_path_fragments {
            assert!(
                !lowered.contains(forbidden),
                "fixture {fixture} must remain offline-safe and free of local/remote path fragment {forbidden}"
            );
        }

        let layer = open_layer(fixture)?;
        let data = layer.data();
        for spec_path in data.spec_paths() {
            if data.spec_type(&spec_path) != Some(SpecType::Attribute) {
                continue;
            }
            let path_text = spec_path.as_str();
            let Some(Value::String(value)) = data
                .try_field(&spec_path, "default")?
                .map(|v| v.into_owned())
            else {
                continue;
            };
            if path_text.ends_with("UNIQUE_ID") {
                assert!(
                    allowed_unique_prefixes
                        .iter()
                        .any(|prefix| value.starts_with(prefix)),
                    "UNIQUE_ID in {fixture} ({value}) must use a synthetic placeholder prefix"
                );
            } else if path_text.ends_with("IfcGUID") || path_text.ends_with("tn__TypeIfcGUID_lB") {
                assert!(
                    allowed_guid_prefixes
                        .iter()
                        .any(|prefix| value.starts_with(prefix)),
                    "IFC GUID in {fixture} ({value}) must use a synthetic placeholder prefix"
                );
            }
        }
    }

    Ok(())
}
