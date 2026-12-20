use super::*;
use viewport_protocol::{HierarchyNodeId, HierarchyNodeReadModel, HierarchyReadModel};

fn provider(revision: u64) -> CurrentHierarchyProjection {
    let parent = SceneAnchor::active_session("/Assembly");
    let first = SceneAnchor::active_session("/Assembly/First");
    let second = SceneAnchor::active_session("/Assembly/Second");
    let parent_id = HierarchyNodeId::for_scene_anchor(&parent);
    let make = |anchor: SceneAnchor, parent_id: Option<HierarchyNodeId>| {
        HierarchyNodeReadModel::scene(
            HierarchyNodeId::for_scene_anchor(&anchor),
            parent_id,
            anchor.prim_path.clone(),
            String::new(),
            anchor,
            None,
            true,
            true,
        )
    };
    CurrentHierarchyProjection::from_read_model(HierarchyReadModel {
        source: HierarchySource::Prim,
        revision,
        nodes: vec![
            make(parent, None),
            make(first, Some(parent_id.clone())),
            make(second, Some(parent_id)),
        ],
    })
}

fn scope() -> FocusScope {
    FocusScope {
        session: None,
        stage_generation: 1,
        scene_revision: 2,
        stream_generation: 3,
    }
}

#[test]
fn promotion_is_hover_only_and_clamps_at_both_ends() {
    let provider = provider(1);
    let raw = SceneAnchor::active_session("/Assembly/First");
    let parent = SceneAnchor::active_session("/Assembly");
    let mut focus = HierarchyHoverFocus::default();
    assert_eq!(
        focus
            .synchronize_point(&scope(), Some(&raw), &provider, false)
            .unwrap(),
        Some(&raw)
    );
    for _ in 0..3 {
        assert_eq!(
            focus
                .step_point(
                    &scope(),
                    Some(&raw),
                    &provider,
                    FocusDirection::Parent,
                    false
                )
                .unwrap(),
            Some(&parent)
        );
    }
    assert_eq!(
        focus
            .synchronize_point(&scope(), Some(&raw), &provider, false)
            .unwrap(),
        Some(&parent)
    );
    for _ in 0..3 {
        assert_eq!(
            focus
                .step_point(
                    &scope(),
                    Some(&raw),
                    &provider,
                    FocusDirection::Child,
                    false
                )
                .unwrap(),
            Some(&raw)
        );
    }
}

#[test]
fn new_hit_provider_revision_and_scope_retire_promotion() {
    let first_provider = provider(1);
    let next_provider = provider(2);
    let first = SceneAnchor::active_session("/Assembly/First");
    let second = SceneAnchor::active_session("/Assembly/Second");
    let parent = SceneAnchor::active_session("/Assembly");
    let mut focus = HierarchyHoverFocus::default();
    focus
        .synchronize_point(&scope(), Some(&first), &first_provider, false)
        .unwrap();
    assert_eq!(
        focus
            .step_point(
                &scope(),
                Some(&first),
                &first_provider,
                FocusDirection::Parent,
                false
            )
            .unwrap(),
        Some(&parent)
    );
    assert_eq!(
        focus
            .step_point(
                &scope(),
                Some(&second),
                &first_provider,
                FocusDirection::Parent,
                false
            )
            .unwrap(),
        Some(&second)
    );
    assert_eq!(
        focus
            .step_point(
                &scope(),
                Some(&second),
                &first_provider,
                FocusDirection::Parent,
                false
            )
            .unwrap(),
        Some(&parent)
    );
    assert_eq!(
        focus
            .step_point(
                &scope(),
                Some(&second),
                &next_provider,
                FocusDirection::Parent,
                false
            )
            .unwrap(),
        Some(&second)
    );
    focus
        .step_point(
            &scope(),
            Some(&second),
            &next_provider,
            FocusDirection::Parent,
            false,
        )
        .unwrap();
    let next_scope = FocusScope {
        stage_generation: 2,
        ..scope()
    };
    assert_eq!(
        focus
            .step_point(
                &next_scope,
                Some(&second),
                &next_provider,
                FocusDirection::Parent,
                false
            )
            .unwrap(),
        Some(&second)
    );
}

#[test]
fn unavailable_hit_and_missing_provider_row_do_not_reuse_previous_focus() {
    let provider = provider(1);
    let raw = SceneAnchor::active_session("/Assembly/First");
    let missing = SceneAnchor::active_session("/Missing");
    let mut focus = HierarchyHoverFocus::default();
    focus
        .synchronize_point(&scope(), Some(&raw), &provider, false)
        .unwrap();
    focus
        .step_point(
            &scope(),
            Some(&raw),
            &provider,
            FocusDirection::Parent,
            false,
        )
        .unwrap();
    assert_eq!(
        focus
            .synchronize_point(&scope(), None, &provider, false)
            .unwrap(),
        None
    );
    assert_eq!(
        focus
            .step_point(
                &scope(),
                Some(&raw),
                &provider,
                FocusDirection::Parent,
                false
            )
            .unwrap(),
        Some(&raw)
    );
    assert_eq!(
        focus.synchronize_point(&scope(), Some(&missing), &provider, false),
        Err(SelectionChainError::MissingAnchor)
    );
    assert_eq!(
        focus.step_point(
            &scope(),
            Some(&missing),
            &provider,
            FocusDirection::Parent,
            false
        ),
        Err(SelectionChainError::MissingAnchor)
    );
}

#[test]
fn virtual_group_promotion_preserves_raw_leaf_and_retires_on_provider_change() {
    use viewport_protocol::HierarchyNodeKind;
    let raw = SceneAnchor::active_session("/Part");
    let group = HierarchyNodeId::new("classification:group");
    let make = |revision| {
        CurrentHierarchyProjection::from_read_model(HierarchyReadModel {
            source: HierarchySource::BimClassification,
            revision,
            nodes: vec![
                HierarchyNodeReadModel::virtual_node_with_kind(
                    group.clone(),
                    None,
                    "Group".to_owned(),
                    String::new(),
                    HierarchyNodeKind::Group,
                    true,
                    true,
                ),
                HierarchyNodeReadModel::scene(
                    HierarchyNodeId::new("classification:part"),
                    Some(group.clone()),
                    "Part".to_owned(),
                    String::new(),
                    raw.clone(),
                    None,
                    true,
                    false,
                ),
            ],
        })
    };
    let first = make(1);
    let mut focus = HierarchyHoverFocus::default();
    assert_eq!(
        focus
            .synchronize_point(&scope(), Some(&raw), &first, false)
            .unwrap(),
        Some(&raw)
    );
    assert_eq!(
        focus
            .step_point(&scope(), Some(&raw), &first, FocusDirection::Parent, false)
            .unwrap(),
        None
    );
    assert_eq!(focus.group_id(), Some(&group));
    assert_eq!(
        focus
            .step_point(&scope(), Some(&raw), &first, FocusDirection::Child, false)
            .unwrap(),
        Some(&raw)
    );
    focus
        .step_point(&scope(), Some(&raw), &first, FocusDirection::Parent, false)
        .unwrap();
    assert_eq!(
        focus
            .synchronize_point(&scope(), Some(&raw), &make(2), false)
            .unwrap(),
        Some(&raw)
    );
    assert_eq!(focus.group_id(), None);
}
