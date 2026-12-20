use super::*;
use viewport_protocol::{HierarchyNodeKind, HierarchyNodeReadModel};

fn anchored(
    id: HierarchyNodeId,
    parent: Option<HierarchyNodeId>,
    anchor: SceneAnchor,
) -> HierarchyNodeReadModel {
    HierarchyNodeReadModel::scene(
        id,
        parent,
        anchor.prim_path.clone(),
        String::new(),
        anchor,
        None,
        true,
        true,
    )
}

fn projection(
    source: HierarchySource,
    nodes: Vec<HierarchyNodeReadModel>,
) -> CurrentHierarchyProjection {
    CurrentHierarchyProjection::from_read_model(HierarchyReadModel {
        source,
        revision: 1,
        nodes,
    })
}

#[test]
fn exact_prim_chain_uses_provider_parent_ids_not_usd_path_prefix() {
    let root = SceneAnchor::active_session("/LogicalGroup");
    let leaf = SceneAnchor::active_session("/AnotherNamespace/Mesh");
    let root_id = HierarchyNodeId::for_scene_anchor(&root);
    let leaf_id = HierarchyNodeId::for_scene_anchor(&leaf);
    let projection = projection(
        HierarchySource::Prim,
        vec![
            anchored(root_id.clone(), None, root.clone()),
            anchored(leaf_id, Some(root_id), leaf.clone()),
        ],
    );
    assert_eq!(
        projection.selectable_ancestor_chain(&leaf).unwrap().targets,
        vec![
            HierarchyFocusTarget::Physical(leaf),
            HierarchyFocusTarget::Physical(root)
        ]
    );
}

#[test]
fn anchored_classification_rows_preserve_exact_instance_identity() {
    let first = SceneAnchor {
        instance_context: Some("first".to_owned()),
        ..SceneAnchor::active_session("/Part")
    };
    let second = SceneAnchor {
        instance_context: Some("second".to_owned()),
        ..first.clone()
    };
    let first_id = HierarchyNodeId::new("classification:first");
    let second_id = HierarchyNodeId::new("classification:second");
    let projection = projection(
        HierarchySource::BimClassification,
        vec![
            anchored(first_id, None, first.clone()),
            anchored(second_id, None, second.clone()),
        ],
    );
    assert_eq!(
        projection
            .selectable_ancestor_chain(&first)
            .unwrap()
            .targets,
        vec![HierarchyFocusTarget::Physical(first)]
    );
    assert_eq!(
        projection
            .selectable_ancestor_chain(&second)
            .unwrap()
            .targets,
        vec![HierarchyFocusTarget::Physical(second)]
    );
    assert_eq!(
        projection.selectable_ancestor_chain(&SceneAnchor::active_session("/Part")),
        Err(SelectionChainError::MissingAnchor)
    );
}

#[test]
fn unselectable_virtual_group_is_not_fabricated_as_a_scene_anchor() {
    let leaf = SceneAnchor::active_session("/Part");
    let root = SceneAnchor::active_session("/Assembly");
    let root_id = HierarchyNodeId::new("classification:root");
    let group_id = HierarchyNodeId::new("classification:group");
    let leaf_id = HierarchyNodeId::new("classification:leaf");
    let projection = projection(
        HierarchySource::BimClassification,
        vec![
            anchored(root_id.clone(), None, root.clone()),
            HierarchyNodeReadModel::virtual_node(
                group_id.clone(),
                Some(root_id),
                "Group".to_owned(),
                String::new(),
                true,
            ),
            anchored(leaf_id, Some(group_id), leaf.clone()),
        ],
    );
    assert_eq!(
        projection.selectable_ancestor_chain(&leaf).unwrap().targets,
        vec![
            HierarchyFocusTarget::Physical(leaf),
            HierarchyFocusTarget::Physical(root)
        ]
    );
}

#[test]
fn selectable_virtual_ancestor_retains_logical_identity() {
    let leaf = SceneAnchor::active_session("/Part");
    let root_id = HierarchyNodeId::new("classification:virtual");
    let projection = projection(
        HierarchySource::BimClassification,
        vec![
            HierarchyNodeReadModel::virtual_node_with_kind(
                root_id.clone(),
                None,
                "Logical group".to_owned(),
                String::new(),
                HierarchyNodeKind::Group,
                true,
                true,
            ),
            anchored(
                HierarchyNodeId::new("classification:leaf"),
                Some(root_id.clone()),
                leaf.clone(),
            ),
        ],
    );
    let chain = projection.selectable_ancestor_chain(&leaf).unwrap();
    assert_eq!(
        chain.targets,
        vec![
            HierarchyFocusTarget::Physical(leaf),
            HierarchyFocusTarget::LogicalGroup(root_id)
        ]
    );
}

#[test]
fn native_occurrence_reverse_mapping_preserves_exact_hit_and_rejects_stale_identity() {
    let semantic = SceneAnchor::active_session("/Part");
    let first = SceneAnchor {
        instance_context: Some("occurrence-0".to_owned()),
        ..semantic.clone()
    };
    let second = SceneAnchor {
        instance_context: Some("occurrence-1".to_owned()),
        ..semantic.clone()
    };
    let stale = SceneAnchor {
        instance_context: Some("occurrence-2".to_owned()),
        ..semantic.clone()
    };
    let root = HierarchyNodeId::new("classification:root");
    let provider = projection(
        HierarchySource::BimClassification,
        vec![
            HierarchyNodeReadModel::virtual_node_with_kind(
                root.clone(),
                None,
                "Root".to_owned(),
                String::new(),
                HierarchyNodeKind::Group,
                true,
                true,
            ),
            anchored(
                HierarchyNodeId::new("classification:leaf"),
                Some(root.clone()),
                semantic,
            ),
        ],
    );
    let scene = SceneAnchorIndex::from_test_entities(vec![
        (first.clone(), bevy::prelude::Entity::from_bits(1)),
        (second.clone(), bevy::prelude::Entity::from_bits(2)),
    ]);
    for raw in [first, second] {
        let chain = provider
            .selectable_ancestor_chain_for_occurrence(&raw, &scene)
            .unwrap();
        assert_eq!(
            chain.targets,
            vec![
                HierarchyFocusTarget::Physical(raw),
                HierarchyFocusTarget::LogicalGroup(root.clone()),
            ]
        );
    }
    assert_eq!(
        provider.selectable_ancestor_chain_for_occurrence(&stale, &scene),
        Err(SelectionChainError::MissingAnchor)
    );
}

#[test]
fn nested_group_resolves_members_and_rejects_incomplete_or_oversized_results() {
    let root = HierarchyNodeId::new("classification:root");
    let nested = HierarchyNodeId::new("classification:nested");
    let leaf = SceneAnchor::active_session("/Part");
    let mut row = anchored(
        HierarchyNodeId::new("classification:leaf"),
        Some(nested.clone()),
        leaf.clone(),
    );
    row.has_children = false;
    let provider = projection(
        HierarchySource::BimClassification,
        vec![
            HierarchyNodeReadModel::virtual_node_with_kind(
                root.clone(),
                None,
                "Root".to_owned(),
                String::new(),
                HierarchyNodeKind::Group,
                true,
                true,
            ),
            HierarchyNodeReadModel::virtual_node_with_kind(
                nested.clone(),
                Some(root.clone()),
                "Nested".to_owned(),
                String::new(),
                HierarchyNodeKind::Group,
                true,
                true,
            ),
            row,
        ],
    );
    assert_eq!(
        provider.selectable_ancestor_chain(&leaf).unwrap().targets,
        vec![
            HierarchyFocusTarget::Physical(leaf.clone()),
            HierarchyFocusTarget::LogicalGroup(nested),
            HierarchyFocusTarget::LogicalGroup(root.clone()),
        ]
    );
    fn aggregate_members_with(
        provider: &CurrentHierarchyProjection,
        group: &HierarchyNodeId,
        resolve: impl FnMut(&SceneAnchor) -> Result<Vec<SceneAnchor>, SelectionChainError>,
    ) -> Result<Vec<SceneAnchor>, SelectionChainError> {
        let mut budget = MAX_SELECTION_TARGETS.saturating_mul(32);
        provider.aggregate_members_with_budget(group, &mut budget, resolve)
    }
    assert_eq!(
        aggregate_members_with(&provider, &root, |anchor| Ok(vec![
            anchor.clone(),
            anchor.clone()
        ])),
        Ok(vec![leaf])
    );
    assert_eq!(
        aggregate_members_with(&provider, &root, |_| Ok(vec![])),
        Err(SelectionChainError::IncompleteGroup)
    );
    assert_eq!(
        aggregate_members_with(&provider, &root, |_| Ok((0..=MAX_SELECTION_TARGETS)
            .map(|i| SceneAnchor::active_session(format!("/Part_{i}")))
            .collect())),
        Err(SelectionChainError::Capacity)
    );
}

#[test]
fn ambiguous_missing_and_cyclic_rows_are_rejected() {
    let raw = SceneAnchor::active_session("/Part");
    let id = HierarchyNodeId::new("first");
    let second = HierarchyNodeId::new("second");
    let duplicate = projection(
        HierarchySource::BimClassification,
        vec![
            anchored(id.clone(), None, raw.clone()),
            anchored(second.clone(), None, raw.clone()),
        ],
    );
    assert_eq!(
        duplicate.selectable_ancestor_chain(&raw),
        Err(SelectionChainError::AmbiguousAnchor)
    );
    let cycle = projection(
        HierarchySource::BimClassification,
        vec![
            anchored(id.clone(), Some(second.clone()), raw.clone()),
            anchored(
                second.clone(),
                Some(id.clone()),
                SceneAnchor::active_session("/Other"),
            ),
        ],
    );
    assert_eq!(
        cycle.selectable_ancestor_chain(&raw),
        Err(SelectionChainError::BrokenTopology)
    );
    let missing = projection(
        HierarchySource::BimClassification,
        vec![anchored(id, Some(second), raw.clone())],
    );
    assert_eq!(
        missing.selectable_ancestor_chain(&raw),
        Err(SelectionChainError::BrokenTopology)
    );
}

#[test]
fn duplicate_prim_ids_do_not_authorize_an_arbitrary_occurrence() {
    let direct = SceneAnchor::active_session("/Part");
    let other = SceneAnchor {
        instance_context: Some("single".to_owned()),
        ..direct.clone()
    };
    let id = HierarchyNodeId::for_scene_anchor(&direct);
    assert_eq!(id, HierarchyNodeId::for_scene_anchor(&other));
    let projection = projection(
        HierarchySource::Prim,
        vec![
            anchored(id.clone(), None, direct.clone()),
            anchored(id, None, other.clone()),
        ],
    );
    assert_eq!(
        projection.selectable_ancestor_chain(&direct),
        Err(SelectionChainError::AmbiguousAnchor)
    );
    assert_eq!(
        projection.selectable_ancestor_chain(&other),
        Err(SelectionChainError::AmbiguousAnchor)
    );
}

#[test]
fn hierarchy_visibility_modes_are_independent_of_residency_and_atomic() {
    let visible = SceneAnchor::active_session("/VisibleNonresident");
    let hidden = SceneAnchor::active_session("/Hidden");
    let members = vec![visible.clone(), hidden.clone()];
    assert_eq!(
        filter_members_by_visibility(members.clone(), HierarchyGroupSelectionMode::All, |_| {
            panic!("All must not consult presentation visibility")
        })
        .unwrap(),
        members
    );
    assert_eq!(
        filter_members_by_visibility(members.clone(), HierarchyGroupSelectionMode::Visible, |a| {
            Some(a == &visible)
        })
        .unwrap(),
        vec![visible]
    );
    assert!(
        filter_members_by_visibility(
            members.clone(),
            HierarchyGroupSelectionMode::Visible,
            |_| Some(false)
        )
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        filter_members_by_visibility(members, HierarchyGroupSelectionMode::Visible, |a| {
            (a != &hidden).then_some(true)
        }),
        Err(SelectionChainError::IncompleteGroup)
    );
}
