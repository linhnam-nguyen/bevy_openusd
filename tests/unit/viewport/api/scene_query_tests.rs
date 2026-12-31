use super::generic::search_hierarchy_generic;
use super::*;

use crate::viewport::rendering::scene::hierarchy::CurrentHierarchyProjection;
use viewport_protocol::{HierarchyNodeId, SceneAnchor};

fn node(
    path: &str,
    parent: Option<&str>,
    name: &str,
    usd_display_name: Option<&str>,
) -> viewport_protocol::PrimNodeReadModel {
    viewport_protocol::PrimNodeReadModel {
        anchor: SceneAnchor::active_session(path),
        parent: parent.map(SceneAnchor::active_session),
        label: name.to_owned(),
        display_name: usd_display_name.map(str::to_owned),
        visible: true,
        has_children: false,
        movable_import_root: false,
    }
}

fn hierarchy(nodes: &[viewport_protocol::PrimNodeReadModel]) -> std::sync::Arc<HierarchyReadModel> {
    CurrentHierarchyProjection::from_prim_nodes(nodes, 1).snapshot()
}

#[test]
fn search_returns_ancestor_pages_for_reveal() {
    let nodes = vec![
        node("/World", None, "World", None),
        node("/World/Environment", Some("/World"), "Environment", None),
        node(
            "/World/Environment/Door",
            Some("/World/Environment"),
            "Door",
            None,
        ),
    ];

    let (total, matches) = search_hierarchy(&hierarchy(&nodes), "door", 0, 10);

    assert_eq!(total, 1);
    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0].anchor.as_ref().unwrap().prim_path,
        "/World/Environment/Door"
    );
    assert_eq!(
        matches[0]
            .reveal_pages
            .iter()
            .map(|page| page.parent.as_ref().map(|parent| parent.prim_path.as_str()))
            .collect::<Vec<_>>(),
        vec![None, Some("/World"), Some("/World/Environment")]
    );
}

#[test]
fn search_matches_projected_names_only_and_preserves_context() {
    let nodes = vec![
        node("/root", None, "root", None),
        node("/root/name1", Some("/root"), "name1", None),
        node("/root/name1/name2", Some("/root/name1"), "name2", None),
        node(
            "/root/name1/name2/name3",
            Some("/root/name1/name2"),
            "name3",
            None,
        ),
        node("/root/name10", Some("/root"), "name10", None),
        node("/root/name10/name20", Some("/root/name10"), "name20", None),
        node(
            "/Building/Level01/Wall_0042",
            None,
            "Wall_0042",
            Some("Exterior Wall"),
        ),
    ];
    let hierarchy = hierarchy(&nodes);

    let assert_one = |query: &str, path: &str, name: &str| {
        let (total, matches) = search_hierarchy(&hierarchy, query, 0, 10);
        assert_eq!(total, 1, "query {query}");
        assert_eq!(matches.len(), 1, "query {query}");
        assert_eq!(matches[0].name, name);
        assert_eq!(matches[0].breadcrumb, path);
        assert_eq!(
            matches[0]
                .anchor
                .as_ref()
                .map(|anchor| anchor.prim_path.as_str()),
            Some(path)
        );
    };

    assert_one("name2", "/root/name1/name2", "name2");
    assert_one("name3", "/root/name1/name2/name3", "name3");
    assert_one("name1", "/root/name1", "name1");
    assert_one(
        "Exterior Wall",
        "/Building/Level01/Wall_0042",
        "Exterior Wall",
    );
    assert_eq!(search_hierarchy(&hierarchy, "missing", 0, 10).0, 0);
    assert_eq!(search_hierarchy(&hierarchy, "Wall_0042", 0, 10).0, 0);
}

#[test]
fn search_matches_name_fragments_without_numeric_prefix_or_ancestor_false_positives() {
    let nodes = vec![
        node("/root/name1/name2", Some("/root/name1"), "name2", None),
        node(
            "/root/name1/name2/name3",
            Some("/root/name1/name2"),
            "name3",
            None,
        ),
        node("/root/name10/name20", Some("/root/name10"), "name20", None),
        node("/World/ChairB_1", Some("/World"), "ChairB_1", None),
        node("/World/ChairB_2", Some("/World"), "ChairB_2", None),
        node(
            "/World/ExteriorWall_0042",
            Some("/World"),
            "ExteriorWall_0042",
            None,
        ),
        node(
            "/World/Pump-Mechanical-02",
            Some("/World"),
            "Pump-Mechanical-02",
            None,
        ),
    ];
    let hierarchy = hierarchy(&nodes);

    let matching_paths = |query: &str| {
        search_hierarchy(&hierarchy, query, 0, 10)
            .1
            .into_iter()
            .map(|result| result.breadcrumb)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        matching_paths("chair"),
        vec!["/World/ChairB_1", "/World/ChairB_2"]
    );
    assert_eq!(
        matching_paths("cha"),
        vec![
            "/World/ChairB_1",
            "/World/ChairB_2",
            "/World/Pump-Mechanical-02",
        ]
    );
    assert_eq!(
        matching_paths("hair"),
        vec!["/World/ChairB_1", "/World/ChairB_2"]
    );
    assert_eq!(
        matching_paths("chairb"),
        vec!["/World/ChairB_1", "/World/ChairB_2"]
    );
    assert_eq!(
        matching_paths("b"),
        vec!["/World/ChairB_1", "/World/ChairB_2"]
    );
    assert_eq!(matching_paths("1"), vec!["/World/ChairB_1"]);
    assert_eq!(matching_paths("chairb_1"), vec!["/World/ChairB_1"]);
    assert_eq!(matching_paths("0042"), vec!["/World/ExteriorWall_0042"]);
    assert_eq!(
        matching_paths("mechanical"),
        vec!["/World/Pump-Mechanical-02"]
    );
    assert_eq!(matching_paths("name2"), vec!["/root/name1/name2"]);
    assert_eq!(matching_paths("name20"), vec!["/root/name10/name20"]);
}

#[test]
fn search_is_decoupled_from_prim_paths_for_synthetic_projections() {
    let category = viewport_protocol::HierarchyNodeReadModel::virtual_node(
        HierarchyNodeId("category-a".to_owned()),
        None,
        "Category A".to_owned(),
        "Category A".to_owned(),
        true,
    );
    let group = viewport_protocol::HierarchyNodeReadModel::virtual_node(
        HierarchyNodeId("group-b".to_owned()),
        Some(category.id.clone()),
        "Group B".to_owned(),
        "Category A/Group B".to_owned(),
        true,
    );
    let object = viewport_protocol::HierarchyNodeReadModel::virtual_node(
        HierarchyNodeId("object-c".to_owned()),
        Some(group.id.clone()),
        "Object C".to_owned(),
        "Category A/Group B/Object C".to_owned(),
        false,
    );
    let hierarchy = HierarchyReadModel {
        source: viewport_protocol::HierarchySource::BimClassification,
        revision: 1,
        nodes: vec![category, group, object],
    };

    let (total, matches) = search_hierarchy(&hierarchy, "Object C", 0, 10);
    assert_eq!(total, 1);
    assert_eq!(matches[0].name, "Object C");
    assert_eq!(matches[0].breadcrumb, "Category A/Group B/Object C");
    assert!(matches[0].anchor.is_none());
    assert_eq!(search_hierarchy(&hierarchy, "Different", 0, 10).0, 0);
}

#[test]
fn search_paginates_boundary_aware_projected_names_without_path_matching() {
    let nodes = vec![
        node("/World/Left/Door", Some("/World/Left"), "Door", None),
        node("/World/Right/Door", Some("/World/Right"), "Door", None),
        node("/World/DoorPanel", Some("/World"), "DoorPanel", None),
    ];
    let hierarchy = hierarchy(&nodes);

    let (total, first) = search_hierarchy(&hierarchy, "door", 0, 1);
    assert_eq!(total, 3);
    assert_eq!(first[0].breadcrumb, "/World/DoorPanel");

    let (_, second) = search_hierarchy(&hierarchy, "door", 1, 1);
    assert_eq!(second[0].breadcrumb, "/World/Left/Door");
    let (_, third) = search_hierarchy(&hierarchy, "door", 2, 1);
    assert_eq!(third[0].breadcrumb, "/World/Right/Door");
    assert_eq!(search_hierarchy(&hierarchy, "doorpanel", 0, 10).0, 1);
    assert_eq!(search_hierarchy(&hierarchy, "World", 0, 10).0, 0);
}

#[test]
fn generic_search_preserves_provider_ids_and_virtual_reveal_pages() {
    let category = viewport_protocol::HierarchyNodeReadModel::virtual_node(
        HierarchyNodeId::new("bim-category-walls"),
        None,
        "Walls".to_owned(),
        "Walls".to_owned(),
        true,
    );
    let leaf = viewport_protocol::HierarchyNodeReadModel::scene(
        HierarchyNodeId::new("bim-element-42-wall"),
        Some(category.id.clone()),
        "42-Wall".to_owned(),
        "Walls/42-Wall".to_owned(),
        SceneAnchor::active_session("/World/Wall"),
        None,
        true,
        false,
    );
    let hierarchy = HierarchyReadModel {
        source: viewport_protocol::HierarchySource::BimClassification,
        revision: 2,
        nodes: vec![category.clone(), leaf],
    };

    let (total, matches) = search_hierarchy_generic(&hierarchy, "42-wall", 0, 10);

    assert_eq!(total, 1);
    assert_eq!(
        matches[0].node_id,
        HierarchyNodeId::new("bim-element-42-wall")
    );
    assert_eq!(matches[0].reveal_pages[0].parent_id, None);
    assert_eq!(matches[0].reveal_pages[1].parent_id, Some(category.id));
}

#[test]
fn generic_search_preserves_mixed_visibility_state() {
    let mut group = viewport_protocol::HierarchyNodeReadModel::virtual_node(
        HierarchyNodeId::new("bim-group-windows"),
        None,
        "Fenêtres".to_owned(),
        "Fenêtres".to_owned(),
        true,
    );
    group.set_visibility(viewport_protocol::HierarchyVisibilityState::Mixed);
    let hierarchy = HierarchyReadModel {
        source: viewport_protocol::HierarchySource::BimClassification,
        revision: 3,
        nodes: vec![group],
    };

    let (total, matches) = search_hierarchy_generic(&hierarchy, "fenêtres", 0, 10);

    assert_eq!(total, 1);
    assert_eq!(matches[0].visible, true);
    assert_eq!(
        matches[0].visibility,
        viewport_protocol::HierarchyVisibilityState::Mixed
    );
}

#[test]
fn latest_mailbox_replaces_pending_values_without_backlog() {
    let mailbox = LatestMailbox::new();
    for value in 0..10_000 {
        assert!(mailbox.replace(value).is_ok());
    }

    assert_eq!(mailbox.take(), Some(9_999));
    assert_eq!(mailbox.take(), None);
    mailbox.close();
    assert_eq!(mailbox.replace(10), Err(10));
}

#[test]
fn search_worker_preserves_activation_generation_with_immutable_input() {
    let service = SceneQueryService::default();
    let hierarchy = hierarchy(&[]);
    assert!(service.submit_search(
        "generation-query".to_owned(),
        crate::api::CommandOrigin::TrustedLocal,
        "unused".to_owned(),
        0,
        10,
        hierarchy,
        viewport_protocol::HierarchySource::Prim,
        false,
        42,
    ));

    for _ in 0..200 {
        if let Some(result) = service.drain_results().into_iter().next() {
            let SearchResult::Hierarchy {
                activation_generation,
                ..
            } = result
            else {
                panic!("expected hierarchy result");
            };
            assert_eq!(activation_generation, 42);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("search worker did not return a generation-tagged result");
}
