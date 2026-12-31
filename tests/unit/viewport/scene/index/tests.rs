use super::*;
use crate::viewport::rendering::scene::HierarchyPageIndex;
use crate::viewport::rendering::scene::hierarchy::CurrentHierarchyProjection;
use crate::viewport::stage::Spawned;
use bevy::asset::Assets;
use bevy::ecs::hierarchy::ChildOf;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use usd_bevy::{LiveStage, LiveStagePlugin, LiveStageSet, UsdPlugin};
use viewport_protocol::{
    HierarchyNodeId, HierarchyNodeKind, HierarchyNodeReadModel, HierarchyReadModel,
    HierarchySource, HierarchyVisibilityState, MAX_SCENE_PAGE_SIZE, ViewportEvent,
};

#[path = "incremental_tests.rs"]
mod incremental_tests;

#[path = "logical_hierarchy_tests.rs"]
mod logical_hierarchy_tests;

fn node(path: &str, parent: Option<&str>, label: &str) -> PrimNodeReadModel {
    PrimNodeReadModel {
        anchor: SceneAnchor::active_session(path),
        parent: parent.map(SceneAnchor::active_session),
        label: label.to_owned(),
        display_name: Some(label.to_owned()),
        visible: true,
        has_children: false,
        movable_import_root: false,
    }
}

#[test]
fn semantic_path_resolution_preserves_runtime_reveal_pages() {
    let index = SceneAnchorIndex::from_test_nodes(vec![
        node("/World", None, "World"),
        node("/World/Environment", Some("/World"), "Environment"),
        node(
            "/World/Environment/Door",
            Some("/World/Environment"),
            "Door",
        ),
    ]);

    let result = index
        .search_match_for_path("/World/Environment/Door")
        .expect("semantic row resolves to a runtime node");
    assert_eq!(result.label, "Door");
    assert_eq!(result.reveal_pages.len(), 3);
    assert_eq!(result.reveal_pages[0].parent, None);
    assert_eq!(
        result.reveal_pages[1]
            .parent
            .as_ref()
            .map(|anchor| anchor.prim_path.as_str()),
        Some("/World")
    );
    assert_eq!(
        result.reveal_pages[2]
            .parent
            .as_ref()
            .map(|anchor| anchor.prim_path.as_str()),
        Some("/World/Environment")
    );
}

#[test]
fn prim_name_projection_uses_only_the_final_path_segment() {
    assert_eq!(prim_name("/root/name1/name2/name3"), "name3");
    assert_eq!(prim_name("/Architecture/Level01/Wall_0042"), "Wall_0042");
}

#[test]
fn dense_scene_index_pages_and_reveal_metadata_are_bounded() {
    let nodes = (0..40_000)
        .map(|index| {
            let path = format!("/World/Element{index:05}");
            node(&path, None, &format!("Element {index:05}"))
        })
        .collect::<Vec<_>>();

    let started = std::time::Instant::now();
    let index = SceneAnchorIndex::from_test_nodes(nodes);
    let build_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let page = index.children_page(None, 17, 128);

    assert_eq!(page.total, 40_000);
    assert_eq!(page.nodes.len(), 128);
    assert_eq!(page.nodes[0].anchor.prim_path, "/World/Element02176");
    let match_result = index
        .search_match_for_path("/World/Element39999")
        .expect("path posting resolves the node without ancestry reconstruction");
    assert_eq!(match_result.reveal_pages.len(), 1);
    assert_eq!(match_result.reveal_pages[0].page, 624);

    eprintln!(
        "M8-OR3-C6 dense scene index: nodes=40000 build_ms={build_ms:.3} page_nodes={}",
        page.nodes.len()
    );
}

#[test]
fn hierarchy_snapshot_reuses_cached_projection() {
    let projection =
        CurrentHierarchyProjection::from_prim_nodes(&[node("/World", None, "World")], 1);

    let first = projection.snapshot();
    let second = projection.snapshot();

    assert!(std::sync::Arc::ptr_eq(&first, &second));
}

#[test]
fn shared_provider_projection_installs_arc_and_matching_page_index() {
    let read_model = std::sync::Arc::new(viewport_protocol::HierarchyReadModel {
        source: viewport_protocol::HierarchySource::BimClassification,
        revision: 3,
        nodes: Vec::new(),
    });
    let page_index = HierarchyPageIndex::from_read_model(&read_model);
    let projection = CurrentHierarchyProjection::from_shared_parts(
        std::sync::Arc::clone(&read_model),
        page_index,
    );

    assert!(std::sync::Arc::ptr_eq(&read_model, &projection.snapshot()));
    assert_eq!(projection.children_page(None, 0, 1).unwrap().total, 0);
}

#[test]
fn generic_projection_keeps_snapshot_acquisition_constant_time() {
    let nodes: Vec<PrimNodeReadModel> = (0..2_000)
        .map(|index| {
            let path = format!("/World/Element{index:04}");
            let label = format!("Element {index:04}");
            node(&path, None, &label)
        })
        .collect();

    let projection_started = std::time::Instant::now();
    let projection = CurrentHierarchyProjection::from_prim_nodes(&nodes, 7);
    let projection_elapsed = projection_started.elapsed();

    let snapshot_started = std::time::Instant::now();
    let first = projection.snapshot();
    let snapshot_elapsed = snapshot_started.elapsed();
    let second = projection.snapshot();

    let roots = projection
        .children_page(None, 0, 1_000)
        .expect("root page is valid");
    assert_eq!(roots.total, 2_000);
    assert_eq!(roots.nodes.len(), MAX_SCENE_PAGE_SIZE as usize);
    assert!(roots.has_more);
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert_eq!(first.revision, 7);

    eprintln!(
        "M2-C7 generic projection: nodes={} roots={} projection_ms={:.3} snapshot_us={:.3}",
        nodes.len(),
        roots.total,
        projection_elapsed.as_secs_f64() * 1_000.0,
        snapshot_elapsed.as_secs_f64() * 1_000_000.0,
    );
}

#[test]
fn projection_only_children_churn_does_not_rebuild_the_scene_index() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<CurrentHierarchyProjection>()
        .init_resource::<Spawned>()
        .add_systems(Update, refresh_scene_anchor_index);
    register_scene_index_observers(&mut app);

    let root = app
        .world_mut()
        .spawn(usd_bevy::UsdPrimRef::new("/World"))
        .id();
    app.world_mut().resource_mut::<Spawned>().0 = true;
    app.update();
    app.update();
    let rebuilds_after_prim = app.world().resource::<SceneAnchorIndex>().rebuild_count();
    assert_eq!(rebuilds_after_prim, 0);

    let mut occurrence = usd_bevy::UsdPointOccurrence {
        instancer: "/World".into(),
        logical_id: -7,
        authored: true,
        incarnation: 0,
        masked: false,
    };
    let instance = app
        .world_mut()
        .spawn((ChildOf(root), occurrence.clone()))
        .id();
    app.world_mut().spawn(ChildOf(instance));
    app.update();

    let index = app.world().resource::<SceneAnchorIndex>();
    let anchor = index
        .anchor_for(instance)
        .expect("occurrence anchor created");
    assert_eq!(index.resolve(&anchor), Some(instance));
    assert_eq!(index.children_page(None, 0, 20).total, 1);
    assert_ne!(anchor, SceneAnchor::active_session("/World"));
    occurrence.masked = true;
    app.world_mut()
        .entity_mut(instance)
        .insert(occurrence.clone());
    let index = app.world().resource::<SceneAnchorIndex>();
    assert_eq!(index.anchor_for(instance), Some(anchor.clone()));
    assert_eq!(
        index.visibility_for_anchor(&anchor),
        HierarchyVisibilityState::Hidden
    );
    app.world_mut().despawn(instance);
    occurrence.incarnation = 1;
    let replacement = app.world_mut().spawn((ChildOf(root), occurrence)).id();
    let index = app.world().resource::<SceneAnchorIndex>();
    assert_eq!(index.resolve(&anchor), None);
    assert_ne!(index.anchor_for(replacement), Some(anchor));

    assert_eq!(
        app.world().resource::<SceneAnchorIndex>().rebuild_count(),
        rebuilds_after_prim,
        "renderer-only child attachment must not trigger a whole-scene index walk"
    );
}

fn native_instance_scene_index_app() -> App {
    let stage = usd_support::open_fixture_stage("native_instance_characterization.usda");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<CurrentHierarchyProjection>()
        .init_resource::<Spawned>()
        .add_systems(
            Update,
            refresh_scene_anchor_index.after(LiveStageSet::Reconcile),
        );
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.world_mut().resource_mut::<Spawned>().0 = true;
    app.update();
    app
}

#[test]
fn native_instance_selection_resolves_real_projected_scene_proxy_paths_only() {
    let app = native_instance_scene_index_app();
    let index = app.world().resource::<SceneAnchorIndex>();
    let frame_a = index
        .resolve(&SceneAnchor::active_session("/World/Window_A/Frame"))
        .expect("Window_A frame is indexed from the native projection");
    let frame_b = index
        .resolve(&SceneAnchor::active_session("/World/Window_B/Frame"))
        .expect("Window_B frame is indexed from the native projection");
    assert_ne!(frame_a, frame_b);

    assert_eq!(
        index.anchor_for(frame_a).unwrap().prim_path,
        "/World/Window_A/Frame"
    );
    assert_eq!(
        index.resolve(&SceneAnchor::active_session("/__Prototype_1/Frame")),
        None,
        "prototype paths are not selectable scene identities"
    );
}

#[test]
fn semantic_path_visibility_targets_all_native_occurrences() {
    let first = Entity::from_bits(1);
    let second = Entity::from_bits(2);
    let path = "/World/WindowPrototype/Frame";
    let index = SceneAnchorIndex::from_test_entities(vec![
        (
            SceneAnchor {
                session_id: None,
                prim_path: path.to_owned(),
                instance_context: Some("occurrence-0".to_owned()),
            },
            first,
        ),
        (
            SceneAnchor {
                session_id: None,
                prim_path: path.to_owned(),
                instance_context: Some("occurrence-1".to_owned()),
            },
            second,
        ),
    ]);

    assert_eq!(index.resolve_all_by_prim_path(path), &[first, second]);
}

#[test]
fn classification_visibility_reports_mixed_state_and_restores_groups() {
    use std::collections::HashMap;

    let group_id = HierarchyNodeId::new("bim-group-windows");
    let first_id = HierarchyNodeId::new("bim-leaf-first");
    let second_id = HierarchyNodeId::new("bim-leaf-second");
    let first = HierarchyNodeReadModel::scene(
        first_id.clone(),
        Some(group_id.clone()),
        "first".to_owned(),
        "Fenêtres / first".to_owned(),
        SceneAnchor::active_session("/World/WindowA"),
        None,
        true,
        false,
    );
    let second = HierarchyNodeReadModel::scene(
        second_id.clone(),
        Some(group_id.clone()),
        "second".to_owned(),
        "Fenêtres / second".to_owned(),
        SceneAnchor::active_session("/World/WindowB"),
        None,
        true,
        false,
    );
    let group = HierarchyNodeReadModel::virtual_node_with_kind(
        group_id.clone(),
        None,
        "Fenêtres".to_owned(),
        "Fenêtres".to_owned(),
        HierarchyNodeKind::Group,
        false,
        true,
    );
    let read_model = std::sync::Arc::new(HierarchyReadModel {
        source: HierarchySource::BimClassification,
        revision: 1,
        nodes: vec![group, first, second],
    });
    let page_index = HierarchyPageIndex::from_read_model(&read_model);
    let visibility_index =
        crate::viewport::rendering::scene::HierarchyVisibilityIndex::from_targets(HashMap::from([
            (
                group_id.clone(),
                vec![
                    crate::viewport::rendering::scene::HierarchyVisibilityTarget::PrimPath(
                        "/World/WindowA".to_owned(),
                    ),
                    crate::viewport::rendering::scene::HierarchyVisibilityTarget::PrimPath(
                        "/World/WindowB".to_owned(),
                    ),
                ],
            ),
            (
                first_id.clone(),
                vec![
                    crate::viewport::rendering::scene::HierarchyVisibilityTarget::PrimPath(
                        "/World/WindowA".to_owned(),
                    ),
                ],
            ),
            (
                second_id.clone(),
                vec![
                    crate::viewport::rendering::scene::HierarchyVisibilityTarget::PrimPath(
                        "/World/WindowB".to_owned(),
                    ),
                ],
            ),
        ]));
    let mut projection = CurrentHierarchyProjection::from_shared_parts_with_visibility(
        read_model,
        page_index,
        visibility_index,
    );

    let event = projection
        .apply_visibility(&first_id, false)
        .expect("classification leaf is actionable");
    assert!(matches!(
        event,
        ViewportEvent::HierarchyVisibilityChanged {
            visibility: HierarchyVisibilityState::Hidden,
            ancestors,
            ..
        } if ancestors.iter().any(|ancestor| ancestor.node_id == group_id
            && ancestor.visibility == HierarchyVisibilityState::Mixed)
    ));
    assert_eq!(
        projection
            .snapshot()
            .nodes
            .iter()
            .find(|node| node.id == group_id)
            .unwrap()
            .visibility,
        HierarchyVisibilityState::Mixed
    );

    projection
        .apply_visibility(&group_id, false)
        .expect("classification group is actionable");
    assert!(
        projection
            .snapshot()
            .nodes
            .iter()
            .all(|node| { node.visibility == HierarchyVisibilityState::Hidden })
    );
    projection
        .apply_visibility(&group_id, true)
        .expect("classification group restores all members");
    assert!(
        projection
            .snapshot()
            .nodes
            .iter()
            .all(|node| { node.visibility == HierarchyVisibilityState::Visible })
    );
}

#[test]
fn camera_visual_unload_keeps_logical_tree_rows_without_entity_resolution() {
    let root = node("/Scene", None, "Scene");
    let owner = node("/Scene/Plant", Some("/Scene"), "Plant");
    let geometry = node("/Scene/Plant/Valve", Some("/Scene/Plant"), "Valve");
    let mut index =
        SceneAnchorIndex::from_test_nodes(vec![root.clone(), owner.clone(), geometry.clone()]);
    index.retain_visual_unload_rows(&["/Scene/Plant".to_owned()]);
    index.nodes = vec![root, owner.clone()];
    index.rebuild_logical_dense();
    assert_eq!(
        index.children_page(Some(&owner.anchor), 0, 10).nodes,
        vec![geometry.clone()]
    );
    assert!(index.search_match_for_path("/Scene/Plant/Valve").is_some());
    assert!(index.resolve(&geometry.anchor).is_none());
    index.clear_visual_unload_rows();
    index.rebuild_logical_dense();
    assert!(index.search_match_for_path("/Scene/Plant/Valve").is_none());
}
