use usd_model::CanonicalValue;
use viewport_protocol::{BimPageRequest, BimSearchQuery, CommonValue, SelectionReadModel};

use super::{BimQueryError, BimReadPolicy, BimReadService};

use super::test_fixtures::snapshot;

#[test]
fn property_read_projects_intersection_and_authoritative_units() {
    let snapshot = snapshot();
    let service = BimReadService::new(&snapshot);
    let targets = vec![
        viewport_protocol::SceneAnchor::active_session("/World/WallA"),
        viewport_protocol::SceneAnchor::active_session("/World/WallB"),
    ];
    let selection = SelectionReadModel {
        targets,
        primary: None,
    };
    let result = service
        .read_properties(
            &selection,
            17,
            BimReadPolicy {
                allow_value_edit: true,
            },
        )
        .expect("selected properties read");

    assert_eq!(result.targets, selection.targets);
    assert_eq!(result.selection_revision, 17);
    assert_eq!(result.groups.len(), 1);
    assert_eq!(result.groups[0].properties.len(), 3);
    let mark = result.groups[0]
        .properties
        .iter()
        .find(|property| property.key == "Mark")
        .expect("common Mark property");
    assert!(matches!(mark.value, CommonValue::Multiple));
    assert_eq!(
        mark.target_values,
        vec![
            CanonicalValue::Text("AHU-01".to_owned()),
            CanonicalValue::Text("AHU-02".to_owned()),
        ]
    );
    assert_eq!(
        mark.group_id,
        viewport_protocol::BimPropertyGroupId::SourceFallback
    );
    assert!(mark.editable);

    let width = result.groups[0]
        .properties
        .iter()
        .find(|property| property.key == "Width")
        .expect("common Width property");
    assert_eq!(width.value, CommonValue::Same(CanonicalValue::Real(0.2)));
    assert_eq!(
        width.measurement.as_ref().unwrap().canonical_unit.as_str(),
        "m"
    );
    assert!(width.units.iter().any(|unit| unit.unit.as_str() == "mm"));
}

#[test]
fn property_read_classifies_observed_instance_namespace_without_guessing_values() {
    let mut snapshot = super::test_fixtures::snapshot();
    for path in ["/World/WallA", "/World/WallB"] {
        snapshot
            .entities
            .get_mut(&usd_model::EntityKey::from(if path.ends_with('A') {
                "wall-a"
            } else {
                "wall-b"
            }))
            .expect("fixture wall")
            .properties
            .push(super::test_fixtures::property(
                "BIM:Instance:Surface",
                CanonicalValue::Text("22 m²".to_owned()),
                None,
            ));
    }
    let service = BimReadService::new(&snapshot);
    let selection = SelectionReadModel {
        targets: ["/World/WallA", "/World/WallB"]
            .into_iter()
            .map(viewport_protocol::SceneAnchor::active_session)
            .collect(),
        primary: None,
    };

    let result = service
        .read_properties(&selection, 18, BimReadPolicy::default())
        .expect("selected properties read");
    let source_property = result
        .groups
        .iter()
        .flat_map(|group| group.properties.iter())
        .find(|property| property.key == "BIM:Instance:Surface")
        .expect("observed source property");
    assert_eq!(
        source_property.group_id,
        viewport_protocol::BimPropertyGroupId::Instance
    );
    assert_eq!(source_property.label, "Surface");
    assert_eq!(
        source_property.scope,
        viewport_protocol::BimPropertyScope::Instance
    );
}

#[test]
fn property_read_prefers_authored_display_name_over_stripped_suffix() {
    let mut snapshot = super::test_fixtures::snapshot();
    let wall_a = snapshot
        .entities
        .get_mut(&usd_model::EntityKey::from("wall-a"))
        .expect("wall-a");
    wall_a.properties.push(usd_model::SemanticProperty {
        name: "BIM:Type:tn__Codedassemblage_pFW3".to_owned(),
        value: CanonicalValue::Text("EXT-WALL-01".to_owned()),
        measurement: None,
        display_name: Some("Code d'assemblage".to_owned()),
    });
    wall_a.properties.push(usd_model::SemanticProperty {
        name: "BIM:Instance:tn__Extensioninfrieure_xIYa3".to_owned(),
        value: CanonicalValue::Text("0".to_owned()),
        measurement: None,
        display_name: Some("Extension inférieure".to_owned()),
    });

    let service = BimReadService::new(&snapshot);
    let selection = SelectionReadModel {
        targets: vec![viewport_protocol::SceneAnchor::active_session(
            "/World/WallA",
        )],
        primary: None,
    };

    let result = service
        .read_properties(&selection, 19, BimReadPolicy::default())
        .expect("selected properties read");

    let all_props = result
        .groups
        .iter()
        .flat_map(|g| g.properties.iter())
        .collect::<Vec<_>>();

    let assembly = all_props
        .iter()
        .find(|p| p.key == "BIM:Type:tn__Codedassemblage_pFW3")
        .expect("assembly property");
    assert_eq!(assembly.label, "Code d'assemblage");
    assert_eq!(assembly.scope, viewport_protocol::BimPropertyScope::Type);

    let ext = all_props
        .iter()
        .find(|p| p.key == "BIM:Instance:tn__Extensioninfrieure_xIYa3")
        .expect("extension property");
    assert_eq!(ext.label, "Extension inférieure");
    assert_eq!(ext.scope, viewport_protocol::BimPropertyScope::Instance);
}

#[test]
fn empty_selection_preserves_authoritative_revision() {
    let snapshot = snapshot();
    let service = BimReadService::new(&snapshot);
    let result = service
        .read_properties(&SelectionReadModel::default(), 23, BimReadPolicy::default())
        .expect("empty selection read");

    assert!(result.targets.is_empty());
    assert!(result.groups.is_empty());
    assert_eq!(result.selection_revision, 23);
}

#[test]
fn search_supports_all_variants_and_compiles_one_bounded_regex() {
    let snapshot = snapshot();
    let service = BimReadService::new(&snapshot);

    let names = service
        .search(&BimSearchQuery::PropertyNameRegex {
            pattern: "Mark|Width".to_owned(),
            page: BimPageRequest::new(0, 20),
        })
        .expect("property-name search");
    let viewport_protocol::BimSearchResult::PropertyNames { total, .. } = names else {
        panic!("expected property-name result");
    };
    assert_eq!(total, 2);

    let values = service
        .search(&BimSearchQuery::PropertyValueRegex {
            pattern: "^AHU-0".to_owned(),
            page: BimPageRequest::new(0, 20),
        })
        .expect("property-value search");
    let viewport_protocol::BimSearchResult::PropertyValues { total, .. } = values else {
        panic!("expected property-value result");
    };
    assert_eq!(total, 3);

    let objects = service
        .search(&BimSearchQuery::ObjectPropertyMatch {
            property: "Mark".to_owned(),
            pattern: "^AHU-02$".to_owned(),
            page: BimPageRequest::new(0, 20),
        })
        .expect("object search");
    let viewport_protocol::BimSearchResult::Objects { matches, .. } = objects else {
        panic!("expected object result");
    };
    assert_eq!(matches[0].anchor.prim_path, "/World/WallB");

    let preview = service
        .search(&BimSearchQuery::ReplacementPreview {
            property: "Mark".to_owned(),
            pattern: "^AHU-(\\d+)$".to_owned(),
            replacement: "MEP-AHU-${1}".to_owned(),
            page: BimPageRequest::new(0, 20),
        })
        .expect("replacement preview");
    let viewport_protocol::BimSearchResult::ReplacementPreview { rows, .. } = preview else {
        panic!("expected replacement result");
    };
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .any(|row| { row.old_value == "AHU-01" && row.proposed_value == "MEP-AHU-01" })
    );
    let first = rows
        .iter()
        .find(|row| row.old_value == "AHU-01")
        .expect("typed replacement row");
    assert_eq!(
        first.expected_old_value,
        CanonicalValue::Text("AHU-01".to_owned())
    );
    assert_eq!(
        first.proposed_canonical_value,
        Some(CanonicalValue::Text("MEP-AHU-01".to_owned()))
    );

    let invalid = service.search(&BimSearchQuery::PropertyValueRegex {
        pattern: "(".to_owned(),
        page: BimPageRequest::new(0, 20),
    });
    assert!(matches!(invalid, Err(BimQueryError::InvalidRegex(_))));
}

#[test]
fn search_pages_are_deterministic_with_a_bounded_window() {
    let snapshot = snapshot();
    let service = BimReadService::new(&snapshot);
    let page = BimPageRequest::new(1, 1);

    let objects = service
        .search(&BimSearchQuery::ObjectPropertyMatch {
            property: "Mark".to_owned(),
            pattern: "^AHU".to_owned(),
            page,
        })
        .expect("object search page");
    let viewport_protocol::BimSearchResult::Objects { matches, .. } = objects else {
        panic!("expected object result");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].anchor.prim_path, "/World/WallA");

    let preview = service
        .search(&BimSearchQuery::ReplacementPreview {
            property: "Mark".to_owned(),
            pattern: "^AHU".to_owned(),
            replacement: "MEP".to_owned(),
            page,
        })
        .expect("replacement page");
    let viewport_protocol::BimSearchResult::ReplacementPreview { rows, .. } = preview else {
        panic!("expected replacement result");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].old_value, "AHU-01");
}

#[test]
fn property_read_projects_hoops_named_groups_and_parent_bim_entity_hint() {
    use std::collections::HashMap;
    use usd_model::{
        BimClassificationInfo, BimIdentity, EntityKey, EntitySnapshot, HashDigest, IdentitySource,
        SemanticInfo, SemanticProperty, SemanticSnapshot, SnapshotId, SnapshotSource,
        TransformSignature,
    };

    let default_transform = || TransformSignature {
        translation_mm: [0, 0, 0],
        rotation_quantized: [0, 0, 0, 1],
        scale_quantized: [1, 1, 1],
        hash: HashDigest::new([1; HashDigest::BYTE_LEN]),
    };

    let parent_entity = EntitySnapshot {
        key: EntityKey::from("hoops-parent"),
        prim_path: "/Root/tn__Element_01".to_owned(),
        identity_source: IdentitySource::PrimPath,
        transform: default_transform(),
        geometry: None,
        metadata_hash: HashDigest::new([2; HashDigest::BYTE_LEN]),
        full_hash: HashDigest::new([3; HashDigest::BYTE_LEN]),
        semantic: SemanticInfo {
            display_name: Some("Equipment AHU-01".to_owned()),
            bim: BimIdentity {
                element_id: Some("11111111-1111-4111-8111-111111111111-00010001".to_owned()),
                family_name: Some("Air Handler".to_owned()),
            },
            bim_classification: BimClassificationInfo {
                category: Some("Mechanical Equipment".to_owned()),
                family_name: Some("Air Handler".to_owned()),
                type_name: Some("AHU-500".to_owned()),
                category_property: Some("omni:hoops:metadata:Other:Category".to_owned()),
                family_name_property: Some(
                    "omni:hoops:metadata:Other:tn__FamilyName_mA".to_owned(),
                ),
                type_name_property: Some(
                    "omni:hoops:metadata:tn__IdentityData_qC:tn__TypeName_i8".to_owned(),
                ),
            },
            ..Default::default()
        },
        properties: vec![
            SemanticProperty {
                name: "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG".to_owned(),
                value: CanonicalValue::Real(2.9000000000000004),
                measurement: None,
                display_name: Some("omni:hoops:metadata:Constraints:Default Elevation".to_owned()),
            },
            SemanticProperty {
                name: "omni:hoops:metadata:Dimensions:Length".to_owned(),
                value: CanonicalValue::Real(499.99999999999994),
                measurement: None,
                display_name: Some("omni:hoops:metadata:Dimensions:Length".to_owned()),
            },
            SemanticProperty {
                name: "omni:hoops:metadata:tn__IdentityData_qC:Workset".to_owned(),
                value: CanonicalValue::Integer(1699),
                measurement: None,
                display_name: Some("omni:hoops:metadata:Identity Data:Workset".to_owned()),
            },
            SemanticProperty {
                name: "omni:hoops:metadata:UNIQUE_ID".to_owned(),
                value: CanonicalValue::Text(
                    "11111111-1111-4111-8111-111111111111-00010001".to_owned(),
                ),
                measurement: None,
                display_name: Some("omni:hoops:metadata:UNIQUE_ID".to_owned()),
            },
        ],
    };
    let child_mesh = EntitySnapshot {
        key: EntityKey::from("hoops-child-mesh"),
        prim_path: "/Root/tn__Element_01/Mesh".to_owned(),
        identity_source: IdentitySource::PrimPath,
        transform: default_transform(),
        geometry: None,
        metadata_hash: HashDigest::new([4; HashDigest::BYTE_LEN]),
        full_hash: HashDigest::new([5; HashDigest::BYTE_LEN]),
        semantic: SemanticInfo::default(),
        properties: vec![SemanticProperty {
            name: "omni:hoops:material:diffuseColor".to_owned(),
            value: CanonicalValue::NumberArray(vec![0.5, 0.5, 0.5]),
            measurement: None,
            display_name: None,
        }],
    };
    let unrelated_root = EntitySnapshot {
        key: EntityKey::from("root"),
        prim_path: "/Root".to_owned(),
        identity_source: IdentitySource::PrimPath,
        transform: default_transform(),
        geometry: None,
        metadata_hash: HashDigest::new([6; HashDigest::BYTE_LEN]),
        full_hash: HashDigest::new([7; HashDigest::BYTE_LEN]),
        semantic: SemanticInfo::default(),
        properties: Vec::new(),
    };
    let snapshot = SemanticSnapshot {
        snapshot_id: SnapshotId("hoops-props-test".to_owned()),
        source: SnapshotSource::Working {
            session: "hoops-props-test".to_owned(),
            live_revision: 1,
        },
        config_hash: HashDigest::new([0; HashDigest::BYTE_LEN]),
        entities: HashMap::from([
            (parent_entity.key.clone(), parent_entity),
            (child_mesh.key.clone(), child_mesh),
            (unrelated_root.key.clone(), unrelated_root),
        ]),
    };

    let service = BimReadService::new(&snapshot);

    // Selecting the BIM entity directly yields grouped named sections and no parent hint.
    let parent_read = service
        .read_properties(
            &SelectionReadModel {
                targets: vec![viewport_protocol::SceneAnchor::active_session(
                    "/Root/tn__Element_01",
                )],
                primary: None,
            },
            4,
            BimReadPolicy {
                allow_value_edit: true,
            },
        )
        .expect("parent properties read");
    assert!(parent_read.parent_bim_entity.is_none());
    let group_names = parent_read
        .groups
        .iter()
        .map(|group| group.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        group_names,
        vec!["Constraints", "Dimensions", "Identity Data", "Other"]
    );
    assert_eq!(
        parent_read.groups[0].properties[0].label,
        "Default Elevation"
    );
    assert_eq!(
        parent_read.groups[0].properties[0].key,
        "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG"
    );

    // Selecting the child material-only mesh keeps selection on the mesh and exposes parent hint.
    let mesh_read = service
        .read_properties(
            &SelectionReadModel {
                targets: vec![viewport_protocol::SceneAnchor::active_session(
                    "/Root/tn__Element_01/Mesh",
                )],
                primary: None,
            },
            5,
            BimReadPolicy::default(),
        )
        .expect("child mesh properties read");
    assert_eq!(
        mesh_read.targets,
        vec![viewport_protocol::SceneAnchor::active_session(
            "/Root/tn__Element_01/Mesh"
        )]
    );
    assert_eq!(mesh_read.groups.len(), 1);
    assert_eq!(mesh_read.groups[0].name, "Material");
    let hint = mesh_read
        .parent_bim_entity
        .as_ref()
        .expect("child mesh should expose nearest BIM ancestor hint");
    assert_eq!(hint.anchor.prim_path, "/Root/tn__Element_01");
    assert_eq!(hint.display_name, "Equipment AHU-01");
    assert_eq!(hint.property_count, 4);

    // Selecting a root without a BIM ancestor yields no parent hint.
    let root_read = service
        .read_properties(
            &SelectionReadModel {
                targets: vec![viewport_protocol::SceneAnchor::active_session("/Root")],
                primary: None,
            },
            6,
            BimReadPolicy::default(),
        )
        .expect("root properties read");
    assert!(root_read.parent_bim_entity.is_none());

    // Multi-selection never produces a parent hint.
    let multi_read = service
        .read_properties(
            &SelectionReadModel {
                targets: vec![
                    viewport_protocol::SceneAnchor::active_session("/Root/tn__Element_01/Mesh"),
                    viewport_protocol::SceneAnchor::active_session("/Root"),
                ],
                primary: None,
            },
            7,
            BimReadPolicy::default(),
        )
        .expect("multi selection properties read");
    assert!(multi_read.parent_bim_entity.is_none());
}

#[test]
fn search_matches_readable_localized_labels_and_raw_keys_and_projects_metadata() {
    use std::collections::HashMap;
    use usd_model::{
        BimIdentity, EntityKey, EntitySnapshot, HashDigest, IdentitySource, SemanticInfo,
        SemanticProperty, SemanticSnapshot, SnapshotId, SnapshotSource, TransformSignature,
    };

    let entity = EntitySnapshot {
        key: EntityKey::from("hoops-elem"),
        prim_path: "/Root/tn__Niveau7_j7".to_owned(),
        identity_source: IdentitySource::PrimPath,
        transform: TransformSignature {
            translation_mm: [0, 0, 0],
            rotation_quantized: [0, 0, 0, 1],
            scale_quantized: [1, 1, 1],
            hash: HashDigest::new([1; HashDigest::BYTE_LEN]),
        },
        geometry: None,
        metadata_hash: HashDigest::new([2; HashDigest::BYTE_LEN]),
        full_hash: HashDigest::new([3; HashDigest::BYTE_LEN]),
        semantic: SemanticInfo {
            display_name: Some("Niveau 7".to_owned()),
            bim: BimIdentity {
                element_id: Some("b18e2998-b15d-43dc-93f3-86bef014a9ad-000458e4".to_owned()),
                family_name: Some("Level".to_owned()),
            },
            ..Default::default()
        },
        properties: vec![SemanticProperty {
            name: "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG".to_owned(),
            value: CanonicalValue::Text("20.0".to_owned()),
            measurement: None,
            display_name: Some("omni:hoops:metadata:Constraints:Default Elevation".to_owned()),
        }],
    };
    let snapshot = SemanticSnapshot {
        snapshot_id: SnapshotId("hoops-search-test".to_owned()),
        source: SnapshotSource::Working {
            session: "hoops-search-test".to_owned(),
            live_revision: 1,
        },
        config_hash: HashDigest::new([0; HashDigest::BYTE_LEN]),
        entities: HashMap::from([(entity.key.clone(), entity)]),
    };
    let service = BimReadService::new(&snapshot);

    for pattern in [
        "Default Elevation",
        "Constraints: Default Elevation",
        "tn__DefaultElevation_tG",
    ] {
        let result = service
            .search(&BimSearchQuery::PropertyNameRegex {
                pattern: pattern.to_owned(),
                page: BimPageRequest::new(0, 20),
            })
            .expect("property name search");
        let viewport_protocol::BimSearchResult::PropertyNames { matches, .. } = result else {
            panic!("expected property names result");
        };
        assert_eq!(matches.len(), 1, "pattern {pattern} must match once");
        assert_eq!(
            matches[0].name,
            "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG"
        );
        assert_eq!(matches[0].label.as_deref(), Some("Default Elevation"));
        assert_eq!(matches[0].group.as_deref(), Some("Constraints"));
    }

    let objects = service
        .search(&BimSearchQuery::ObjectPropertyMatch {
            property: "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG".to_owned(),
            pattern: "^20\\.0$".to_owned(),
            page: BimPageRequest::new(0, 20),
        })
        .expect("object match");
    let viewport_protocol::BimSearchResult::Objects { matches, .. } = objects else {
        panic!("expected object match result");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].label, "Niveau 7");
    assert_eq!(
        matches[0].property_label.as_deref(),
        Some("Default Elevation")
    );
    assert_eq!(matches[0].property_group.as_deref(), Some("Constraints"));

    let preview = service
        .search(&BimSearchQuery::ReplacementPreview {
            property: "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG".to_owned(),
            pattern: "^20\\.0$".to_owned(),
            replacement: "21.0".to_owned(),
            page: BimPageRequest::new(0, 20),
        })
        .expect("replacement preview");
    let viewport_protocol::BimSearchResult::ReplacementPreview { rows, .. } = preview else {
        panic!("expected replacement preview");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "Niveau 7");
    assert_eq!(rows[0].property_label.as_deref(), Some("Default Elevation"));
    assert_eq!(rows[0].property_group.as_deref(), Some("Constraints"));
}

#[test]
fn multi_selection_property_read_uses_first_non_empty_display_name_across_entities() {
    use std::collections::HashMap;
    use usd_model::{
        EntityKey, EntitySnapshot, HashDigest, IdentitySource, SemanticInfo, SemanticProperty,
        SemanticSnapshot, SnapshotId, SnapshotSource, TransformSignature,
    };

    let transform = || TransformSignature {
        translation_mm: [0, 0, 0],
        rotation_quantized: [0, 0, 0, 1],
        scale_quantized: [1, 1, 1],
        hash: HashDigest::new([1; HashDigest::BYTE_LEN]),
    };
    let entity_without_display = EntitySnapshot {
        key: EntityKey::from("e-1"),
        prim_path: "/Root/ElemA".to_owned(),
        identity_source: IdentitySource::PrimPath,
        transform: transform(),
        geometry: None,
        metadata_hash: HashDigest::new([2; HashDigest::BYTE_LEN]),
        full_hash: HashDigest::new([3; HashDigest::BYTE_LEN]),
        semantic: SemanticInfo::default(),
        properties: vec![SemanticProperty {
            name: "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG".to_owned(),
            value: CanonicalValue::Real(2.5),
            measurement: None,
            display_name: None,
        }],
    };
    let entity_with_display = EntitySnapshot {
        key: EntityKey::from("e-2"),
        prim_path: "/Root/ElemB".to_owned(),
        identity_source: IdentitySource::PrimPath,
        transform: transform(),
        geometry: None,
        metadata_hash: HashDigest::new([4; HashDigest::BYTE_LEN]),
        full_hash: HashDigest::new([5; HashDigest::BYTE_LEN]),
        semantic: SemanticInfo::default(),
        properties: vec![SemanticProperty {
            name: "omni:hoops:metadata:Constraints:tn__DefaultElevation_tG".to_owned(),
            value: CanonicalValue::Real(3.0),
            measurement: None,
            display_name: Some("omni:hoops:metadata:Constraints:Default Elevation".to_owned()),
        }],
    };
    let snapshot = SemanticSnapshot {
        snapshot_id: SnapshotId("multi-display-name".to_owned()),
        source: SnapshotSource::Working {
            session: "multi-display-name".to_owned(),
            live_revision: 1,
        },
        config_hash: HashDigest::new([0; HashDigest::BYTE_LEN]),
        entities: HashMap::from([
            (entity_without_display.key.clone(), entity_without_display),
            (entity_with_display.key.clone(), entity_with_display),
        ]),
    };
    let service = BimReadService::new(&snapshot);
    let properties = service
        .read_properties(
            &SelectionReadModel {
                targets: vec![
                    viewport_protocol::SceneAnchor::active_session("/Root/ElemA"),
                    viewport_protocol::SceneAnchor::active_session("/Root/ElemB"),
                ],
                primary: None,
            },
            1,
            BimReadPolicy::default(),
        )
        .expect("multi-selection read");
    assert_eq!(properties.groups.len(), 1);
    assert_eq!(properties.groups[0].name, "Constraints");
    assert_eq!(properties.groups[0].properties.len(), 1);
    assert_eq!(
        properties.groups[0].properties[0].label,
        "Default Elevation"
    );
    assert_eq!(
        properties.groups[0].properties[0].value,
        viewport_protocol::CommonValue::Multiple
    );
}
