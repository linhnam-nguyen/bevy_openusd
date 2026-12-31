use super::*;

use crate::viewport::rendering::scene::SelectedTargets;

fn bounds(min: Vec3, max: Vec3) -> SectionBoxBounds {
    SectionBoxBounds { min, max }
}

fn shift_ulp(mut value: f32, steps: i32) -> f32 {
    for _ in 0..steps.abs() {
        value = if steps > 0 {
            value.next_up()
        } else {
            value.next_down()
        };
    }
    value
}

fn assert_planes_keep_bounds_with_ulp_margin(
    fitted: SectionBoxBounds,
    planes: &SectionBoxClipPlanes,
) {
    let center = fitted.min * 0.5 + fitted.max * 0.5;
    let mut sample_points = Vec::with_capacity(14);
    for corner in 0..8 {
        sample_points.push(Vec3::new(
            if corner & 1 == 0 {
                fitted.min.x
            } else {
                fitted.max.x
            },
            if corner & 2 == 0 {
                fitted.min.y
            } else {
                fitted.max.y
            },
            if corner & 4 == 0 {
                fitted.min.z
            } else {
                fitted.max.z
            },
        ));
    }
    sample_points.extend([
        Vec3::new(fitted.min.x, center.y, center.z),
        Vec3::new(fitted.max.x, center.y, center.z),
        Vec3::new(center.x, fitted.min.y, center.z),
        Vec3::new(center.x, fitted.max.y, center.z),
        Vec3::new(center.x, center.y, fitted.min.z),
        Vec3::new(center.x, center.y, fitted.max.z),
    ]);

    for point in sample_points {
        for (index, plane) in planes.planes.iter().enumerate() {
            let signed_distance = plane.truncate().dot(point) + plane.w;
            assert!(
                signed_distance > 0.0,
                "plane {index} must strictly enclose {point:?} (signed distance {signed_distance})"
            );
        }
        for axis in 0..3 {
            for steps in [-8, 8] {
                let mut perturbed = point;
                perturbed[axis] = shift_ulp(perturbed[axis], steps);
                for (index, plane) in planes.planes.iter().enumerate() {
                    let signed_distance = plane.truncate().dot(perturbed) + plane.w;
                    assert!(
                        signed_distance >= 0.0,
                        "plane {index} rejected {steps:+} ULP axis-{axis} perturbation {perturbed:?} (signed distance {signed_distance})"
                    );
                }
            }
        }
    }
}

fn assert_fitted_encloses_with_bounded_clearance(
    fitted: SectionBoxBounds,
    transform: Transform,
    planes: &SectionBoxClipPlanes,
    max_total_clearance: Vec3,
) {
    let expected_center = fitted.min * 0.5 + fitted.max * 0.5;
    let raw_size = (fitted.max - fitted.min).max(Vec3::ZERO);
    let total_clearance = transform.scale - raw_size;
    assert_eq!(transform.translation, expected_center);
    assert!(
        total_clearance.cmpgt(Vec3::ZERO).all(),
        "fitted scale {scale:?} must strictly enclose raw size {raw_size:?}",
        scale = transform.scale
    );
    assert!(
        total_clearance.cmple(max_total_clearance).all(),
        "total clearance {total_clearance:?} exceeded bound {max_total_clearance:?}"
    );
    assert!(
        transform
            .scale
            .cmpge(Vec3::splat(face::MIN_SECTION_BOX_THICKNESS))
            .all()
    );
    assert_planes_keep_bounds_with_ulp_margin(fitted, planes);
}

#[test]
fn aggregate_bounds_contain_every_selected_renderable() {
    let mut aggregate = bounds(Vec3::splat(1.0), Vec3::splat(2.0));
    aggregate.include(bounds(Vec3::splat(-4.0), Vec3::splat(-3.0)));
    aggregate.include(bounds(Vec3::splat(5.0), Vec3::splat(9.0)));

    assert!(aggregate.contains(bounds(Vec3::splat(1.0), Vec3::splat(2.0))));
    assert!(aggregate.contains(bounds(Vec3::splat(-4.0), Vec3::splat(-3.0))));
    assert!(aggregate.contains(bounds(Vec3::splat(5.0), Vec3::splat(9.0))));
    assert_eq!(aggregate.min, Vec3::splat(-4.0));
    assert_eq!(aggregate.max, Vec3::splat(9.0));
}

#[test]
fn fit_produces_one_box_transform_and_six_planes() {
    let fitted = bounds(Vec3::new(-2.0, -1.0, 3.0), Vec3::new(0.0, 0.0, 6.0));
    let transform = fit_transform(fitted);
    let planes = SectionBoxClipPlanes::from_bounds(fitted);

    assert_eq!(planes.planes.len(), 6);
    assert_eq!(transform.translation, Vec3::new(-1.0, -0.5, 4.5));
    assert_fitted_encloses_with_bounded_clearance(
        fitted,
        transform,
        &planes,
        Vec3::new(0.002, 0.001, 0.003),
    );
}

#[test]
fn user_adjusted_pose_survives_reference_bounds_update() {
    let adjusted_transform = Transform::from_xyz(8.0, 9.0, 10.0)
        .with_rotation(Quat::from_rotation_y(0.5))
        .with_scale(Vec3::splat(2.0));
    let adjusted_planes = SectionBoxClipPlanes::from_transform(adjusted_transform);
    let next = next_section_box_pose(
        adjusted_transform,
        adjusted_planes,
        SectionBoxPoseAuthority::UserAdjusted,
        true,
        Some(bounds(Vec3::splat(-5.0), Vec3::splat(5.0))),
        false,
    );

    assert_eq!(next.authority, SectionBoxPoseAuthority::UserAdjusted);
    assert_eq!(next.transform, adjusted_transform);
    assert_eq!(next.clip_planes, adjusted_planes);
}

#[test]
fn selection_change_refits_user_adjusted_pose() {
    let adjusted_transform = Transform::from_xyz(8.0, 9.0, 10.0).with_scale(Vec3::splat(2.0));
    let refitted_bounds = bounds(Vec3::ZERO, Vec3::splat(4.0));
    let next = next_section_box_pose(
        adjusted_transform,
        SectionBoxClipPlanes::from_transform(adjusted_transform),
        SectionBoxPoseAuthority::UserAdjusted,
        true,
        Some(refitted_bounds),
        true,
    );

    assert_eq!(next.authority, SectionBoxPoseAuthority::AutoFit);
    assert_eq!(next.transform.translation, Vec3::splat(2.0));
    assert_fitted_encloses_with_bounded_clearance(
        refitted_bounds,
        next.transform,
        &next.clip_planes,
        Vec3::splat(0.003),
    );
}

#[test]
fn direct_selection_changes_advance_bounds_generation_without_disabling_section_box() {
    let large_bounds = bounds(Vec3::splat(-50.0), Vec3::splat(50.0));
    let small_bounds = bounds(Vec3::splat(-2.5), Vec3::splat(2.5));

    let large_generation = next_bounds_context_generation(
        0,
        SectionBoxPoseAuthority::AutoFit,
        None,
        true,
        true,
        Some(large_bounds),
    );
    assert_eq!(large_generation, 1);

    let small_generation = next_bounds_context_generation(
        large_generation,
        SectionBoxPoseAuthority::AutoFit,
        Some(large_bounds),
        true,
        true,
        Some(small_bounds),
    );
    assert_eq!(small_generation, 2);

    let large_generation_again = next_bounds_context_generation(
        small_generation,
        SectionBoxPoseAuthority::AutoFit,
        Some(small_bounds),
        true,
        true,
        Some(large_bounds),
    );
    assert_eq!(large_generation_again, 3);
}

#[test]
fn user_manipulation_preserves_bounds_generation() {
    let small_bounds = bounds(Vec3::splat(-2.5), Vec3::splat(2.5));
    let large_bounds = bounds(Vec3::splat(-50.0), Vec3::splat(50.0));

    let generation = next_bounds_context_generation(
        4,
        SectionBoxPoseAuthority::UserAdjusted,
        Some(small_bounds),
        true,
        false,
        Some(large_bounds),
    );

    assert_eq!(generation, 4);
}

#[test]
fn oriented_transform_produces_six_inside_facing_planes() {
    let transform = Transform {
        translation: Vec3::new(3.0, 4.0, 5.0),
        rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
        scale: Vec3::new(2.0, 4.0, 6.0),
    };
    let planes = SectionBoxClipPlanes::from_transform(transform);
    let center = transform.translation.extend(1.0);

    assert_eq!(planes.planes.len(), 6);
    assert!(
        planes
            .planes
            .iter()
            .all(|plane| plane.dot(center) >= -f32::EPSILON)
    );
}

#[test]
fn empty_geometry_resets_derived_state_without_authored_geometry() {
    let mut state = SectionBoxState {
        enabled: true,
        visible: true,
        targets: vec![SceneAnchor::active_session("/World/Box")],
        transform: Transform::from_xyz(1.0, 2.0, 3.0),
        bounds: Some(bounds(Vec3::ZERO, Vec3::ONE)),
        clip_planes: SectionBoxClipPlanes::from_bounds(bounds(Vec3::ZERO, Vec3::ONE)),
        ..default()
    };
    state.reset_geometry();

    assert!(!state.visible);
    assert_eq!(state.bounds, None);
    assert_eq!(state.transform, Transform::IDENTITY);
    assert_eq!(state.pose_authority, SectionBoxPoseAuthority::AutoFit);
}

#[test]
fn disabling_resets_user_adjustment_and_reenable_refits() {
    let adjusted_transform = Transform::from_xyz(8.0, 9.0, 10.0)
        .with_rotation(Quat::from_rotation_y(0.5))
        .with_scale(Vec3::splat(2.0));
    let adjusted_planes = SectionBoxClipPlanes::from_transform(adjusted_transform);
    let disabled = next_section_box_pose(
        adjusted_transform,
        adjusted_planes,
        SectionBoxPoseAuthority::UserAdjusted,
        false,
        Some(bounds(Vec3::splat(-5.0), Vec3::splat(5.0))),
        false,
    );

    assert_eq!(disabled.authority, SectionBoxPoseAuthority::AutoFit);
    assert_eq!(disabled.transform, Transform::IDENTITY);
    assert_eq!(disabled.clip_planes, SectionBoxClipPlanes::default());

    let refitted_bounds = bounds(Vec3::ZERO, Vec3::splat(4.0));
    let reenabled = next_section_box_pose(
        disabled.transform,
        disabled.clip_planes,
        disabled.authority,
        true,
        Some(refitted_bounds),
        true,
    );
    assert_eq!(reenabled.authority, SectionBoxPoseAuthority::AutoFit);
    assert_eq!(reenabled.transform.translation, Vec3::splat(2.0));
    assert_fitted_encloses_with_bounded_clearance(
        refitted_bounds,
        reenabled.transform,
        &reenabled.clip_planes,
        Vec3::splat(0.003),
    );
}

#[test]
fn unrelated_changes_do_not_require_section_box_reconciliation() {
    // Material-only changes do not affect renderable bounds and never enter
    // the relevant_bounds_changed signal consumed by this coordinator.
    assert!(!should_reconcile_section_box(
        false, false, false, false, false, false
    ));
    assert!(should_reconcile_section_box(
        false, false, false, true, false, false
    ));
    assert!(should_reconcile_section_box(
        false, false, false, false, false, true
    ));
}

#[test]
fn material_only_component_change_does_not_reconcile_section_box() {
    let mut app = App::new();
    app.init_resource::<Assets<StandardMaterial>>();
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((SectionBoxTrackedRenderable, MeshMaterial3d(material)))
        .id();

    let mut state = SectionBoxState::default();
    state.tracked_renderables.insert(entity);
    app.insert_resource(ViewerSettingsState::default())
        .insert_resource(SelectedTargets::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(state)
        .add_systems(Update, sync_section_box_state);
    app.update();

    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.world_mut()
        .entity_mut(entity)
        .insert(MeshMaterial3d(replacement));
    app.update();

    let state = app.world().resource::<SectionBoxState>();
    assert_eq!(state.revision, 0);
    assert!(state.tracked_renderables.contains(&entity));
    assert!(
        app.world()
            .get::<SectionBoxTrackedRenderable>(entity)
            .is_some()
    );
}

fn logical_record(
    path: &str,
    parent: Option<&str>,
    child_count: u32,
) -> crate::cache::scene::hierarchy::LogicalPrimRecord {
    use crate::cache::contract::HierarchyChildCount;
    crate::cache::scene::hierarchy::LogicalPrimRecord {
        anchor: SceneAnchor::active_session(path),
        parent: parent.map(SceneAnchor::active_session),
        prim_path: path.to_owned(),
        label: path.rsplit('/').next().unwrap_or(path).to_owned(),
        display_name: None,
        type_name: Some(if child_count > 0 { "Xform" } else { "Mesh" }.to_owned()),
        child_count: HierarchyChildCount::Known(child_count),
        authored_visible: true,
        geometry_ref: None,
        movable_import_root: false,
    }
}

fn build_parent_with_two_children_app(
    canonical: bool,
    children_unknown: bool,
    bind_second_child: bool,
) -> (App, SceneAnchor, Entity, Entity, Entity) {
    use crate::cache::scene::hierarchy::{
        LogicalHierarchyCandidate, LogicalOccurrence, LogicalOccurrenceForest,
    };
    use std::collections::HashMap;

    let mut app = App::new();
    let parent_anchor = SceneAnchor::active_session("/World/Parent");
    let child_a_anchor = SceneAnchor::active_session("/World/Parent/ChildA");
    let child_b_anchor = SceneAnchor::active_session("/World/Parent/ChildB");

    let child_a = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            GlobalTransform::from_xyz(1.0, 0.0, 0.0),
            Aabb::from_min_max(Vec3::new(-1.0, -2.0, -3.0), Vec3::new(1.0, 2.0, 3.0)),
        ))
        .id();
    let child_b = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            GlobalTransform::from_xyz(10.0, 0.0, 0.0),
            Aabb::from_min_max(Vec3::new(0.0, -1.0, -1.0), Vec3::new(2.0, 3.0, 5.0)),
        ))
        .id();
    let parent = app
        .world_mut()
        .spawn(GlobalTransform::IDENTITY)
        .add_children(&[child_a, child_b])
        .id();

    let records = vec![
        logical_record("/World/Parent", None, 2),
        logical_record("/World/Parent/ChildA", Some("/World/Parent"), 0),
        logical_record("/World/Parent/ChildB", Some("/World/Parent"), 0),
    ];
    let occurrences = HashMap::from([
        (
            parent_anchor.clone(),
            LogicalOccurrence {
                parent: None,
                children_unknown,
                authored_visible: true,
            },
        ),
        (
            child_a_anchor.clone(),
            LogicalOccurrence {
                parent: Some(parent_anchor.clone()),
                children_unknown: false,
                authored_visible: true,
            },
        ),
        (
            child_b_anchor.clone(),
            LogicalOccurrence {
                parent: Some(parent_anchor.clone()),
                children_unknown: false,
                authored_visible: true,
            },
        ),
    ]);

    let mut index = SceneAnchorIndex::default();
    index.install_logical_hierarchy(
        LogicalHierarchyCandidate {
            records,
            forest: LogicalOccurrenceForest {
                occurrences,
                canonical,
            },
        },
        1,
    );
    index.bind_authority_test_resident(parent, &parent_anchor.prim_path);
    index.bind_authority_test_resident(child_a, &child_a_anchor.prim_path);
    if bind_second_child {
        index.bind_authority_test_resident(child_b, &child_b_anchor.prim_path);
    }
    app.insert_resource(index);

    (app, parent_anchor, parent, child_a, child_b)
}

fn eval_contextual_bounds(app: &mut App, targets: Vec<SceneAnchor>) -> Option<SectionBoxBounds> {
    #[derive(Resource, Default)]
    struct ResultSlot(Option<SectionBoxBounds>);
    #[derive(Resource)]
    struct InputTargets(Vec<SceneAnchor>);

    fn system(
        targets: Res<InputTargets>,
        index: Res<SceneAnchorIndex>,
        renderables: Query<bounds::ContextualRenderableItem<'_>>,
        mut slot: ResMut<ResultSlot>,
    ) {
        slot.0 = bounds::contextual_bounds(&targets.0, &index, &renderables);
    }

    app.insert_resource(InputTargets(targets));
    app.insert_resource(ResultSlot::default());
    app.add_systems(Update, system);
    app.update();
    app.world().resource::<ResultSlot>().0
}

#[test]
fn contextual_bounds_returns_exact_union_when_all_logical_children_are_qualified() {
    let (mut app, parent_anchor, _, _, _) = build_parent_with_two_children_app(true, false, true);
    let result = eval_contextual_bounds(&mut app, vec![parent_anchor]);
    assert_eq!(
        result,
        Some(bounds(
            Vec3::new(0.0, -2.0, -3.0),
            Vec3::new(12.0, 3.0, 5.0),
        ))
    );
}

#[test]
fn contextual_bounds_rejects_partial_residency_when_logical_child_is_unbound() {
    let (mut app, parent_anchor, _, _, _) = build_parent_with_two_children_app(true, false, false);
    let result = eval_contextual_bounds(&mut app, vec![parent_anchor]);
    assert_eq!(result, None);
}

#[test]
fn contextual_bounds_rejects_nested_unsupported_descendant_even_with_resident_sibling() {
    use crate::viewport::rendering::residency::GeneratedLodSource;
    use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};

    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    app.world_mut()
        .entity_mut(child_b)
        .insert(GeneratedLodSource(Handle::default()));
    assert_eq!(
        eval_contextual_bounds(&mut app, vec![parent_anchor.clone()]),
        None
    );

    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    app.world_mut()
        .entity_mut(child_b)
        .insert(SkinnedMesh::default());
    assert_eq!(
        eval_contextual_bounds(&mut app, vec![parent_anchor.clone()]),
        None
    );

    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    app.world_mut()
        .entity_mut(child_b)
        .insert(MeshMorphWeights::Value { weights: vec![0.5] });
    assert_eq!(eval_contextual_bounds(&mut app, vec![parent_anchor]), None);
}

#[test]
fn contextual_bounds_rejects_empty_noncanonical_unknown_and_non_finite_inputs() {
    let (mut app, _, _, _, _) = build_parent_with_two_children_app(true, false, true);
    assert_eq!(eval_contextual_bounds(&mut app, Vec::new()), None);

    let (mut app, parent_anchor, _, _, _) = build_parent_with_two_children_app(false, false, true);
    assert_eq!(eval_contextual_bounds(&mut app, vec![parent_anchor]), None);

    let (mut app, parent_anchor, _, _, _) = build_parent_with_two_children_app(true, true, true);
    assert_eq!(eval_contextual_bounds(&mut app, vec![parent_anchor]), None);

    let (mut app, parent_anchor, _, child_a, _) =
        build_parent_with_two_children_app(true, false, true);
    app.world_mut()
        .entity_mut(child_a)
        .insert(GlobalTransform::from_xyz(f32::NAN, 0.0, 0.0));
    assert_eq!(eval_contextual_bounds(&mut app, vec![parent_anchor]), None);

    let (mut app, parent_anchor, _, child_a, _) =
        build_parent_with_two_children_app(true, false, true);
    app.world_mut().entity_mut(child_a).insert(Aabb {
        center: Vec3::ZERO.into(),
        half_extents: Vec3::new(-1.0, 1.0, 1.0).into(),
    });
    assert_eq!(eval_contextual_bounds(&mut app, vec![parent_anchor]), None);
}

#[test]
fn active_contextual_section_clears_instead_of_partial_refit_on_residency_loss() {
    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    let mut settings = ViewerSettingsState::default();
    settings.set_section_box_enabled(true);
    let mut state = SectionBoxState::default();
    state.set_context_targets(vec![parent_anchor], 0);
    app.insert_resource(settings)
        .insert_resource(SelectedTargets::default())
        .insert_resource(state)
        .add_systems(Update, sync_section_box_state);
    app.update();

    let state = app.world().resource::<SectionBoxState>();
    assert!(state.visible);
    assert_eq!(
        state.bounds,
        Some(bounds(
            Vec3::new(0.0, -2.0, -3.0),
            Vec3::new(12.0, 3.0, 5.0),
        ))
    );

    // Losing residency for one expected logical child must invalidate the active
    // contextual section rather than silently shrinking it to ChildA's bounds.
    app.world_mut()
        .resource_mut::<SceneAnchorIndex>()
        .evict_resident_entity(child_b);
    app.update();

    let state = app.world().resource::<SectionBoxState>();
    assert!(!state.visible);
    assert_eq!(state.bounds, None);
    assert_eq!(state.transform, Transform::IDENTITY);
    assert_eq!(state.clip_planes, SectionBoxClipPlanes::default());
}

#[test]
fn contextual_bounds_rejects_bound_logical_child_missing_mesh() {
    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    app.world_mut().entity_mut(child_b).remove::<Mesh3d>();
    assert_eq!(eval_contextual_bounds(&mut app, vec![parent_anchor]), None);
}

#[test]
fn contextual_bounds_accepts_structural_group_with_complete_mesh_children() {
    let (mut app, parent_anchor, _, _, _) = build_parent_with_two_children_app(true, false, true);
    let scope = app
        .world()
        .resource::<SceneAnchorIndex>()
        .complete_logical_scope(&parent_anchor)
        .expect("complete logical scope should be available");
    let parent_entry = scope
        .iter()
        .find(|entry| entry.anchor == parent_anchor)
        .expect("parent occurrence should be included");
    assert!(parent_entry.has_logical_children);
    assert!(!parent_entry.requires_geometry);
    assert_eq!(
        eval_contextual_bounds(&mut app, vec![parent_anchor]),
        Some(bounds(
            Vec3::new(0.0, -2.0, -3.0),
            Vec3::new(12.0, 3.0, 5.0),
        ))
    );
}

#[test]
fn contextual_bounds_rejects_unindexed_non_logical_child_parts() {
    use crate::cache::scene::hierarchy::{
        LogicalHierarchyCandidate, LogicalOccurrence, LogicalOccurrenceForest,
    };
    use std::collections::HashMap;

    let mut app = App::new();
    let mesh_anchor = SceneAnchor::active_session("/World/MultiPart");
    let part_a = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            GlobalTransform::from_xyz(0.0, 0.0, 0.0),
            Aabb::from_min_max(Vec3::new(0.0, 0.0, 0.0), Vec3::new(2.0, 2.0, 2.0)),
        ))
        .id();
    let part_b = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            GlobalTransform::from_xyz(4.0, 0.0, 0.0),
            Aabb::from_min_max(Vec3::new(0.0, 0.0, 0.0), Vec3::new(2.0, 4.0, 3.0)),
        ))
        .id();
    let occurrence_root = app
        .world_mut()
        .spawn(GlobalTransform::IDENTITY)
        .add_children(&[part_a, part_b])
        .id();

    let records = vec![logical_record("/World/MultiPart", None, 0)];
    let occurrences = HashMap::from([(
        mesh_anchor.clone(),
        LogicalOccurrence {
            parent: None,
            children_unknown: false,
            authored_visible: true,
        },
    )]);
    let mut index = SceneAnchorIndex::default();
    index.install_logical_hierarchy(
        LogicalHierarchyCandidate {
            records,
            forest: LogicalOccurrenceForest {
                occurrences,
                canonical: true,
            },
        },
        1,
    );
    index.bind_authority_test_resident(occurrence_root, &mesh_anchor.prim_path);
    app.insert_resource(index);

    // Unindexed non-logical child parts cannot prove expected part completeness,
    // so contextual_bounds fails closed whether all parts are present, one loses
    // Mesh3d, or one is detached/despawned.
    assert_eq!(
        eval_contextual_bounds(&mut app, vec![mesh_anchor.clone()]),
        None
    );

    app.world_mut().entity_mut(part_b).despawn();
    assert_eq!(eval_contextual_bounds(&mut app, vec![mesh_anchor]), None);
}

#[test]
fn active_contextual_section_clears_and_recovers_on_child_mesh_removal() {
    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    let mut settings = ViewerSettingsState::default();
    settings.set_section_box_enabled(true);
    let mut state = SectionBoxState::default();
    state.set_context_targets(vec![parent_anchor], 0);
    app.insert_resource(settings)
        .insert_resource(SelectedTargets::default())
        .insert_resource(state)
        .add_systems(Update, sync_section_box_state);
    app.update();

    let expected_union = bounds(Vec3::new(0.0, -2.0, -3.0), Vec3::new(12.0, 3.0, 5.0));
    let state = app.world().resource::<SectionBoxState>();
    assert!(state.visible);
    assert_eq!(state.bounds, Some(expected_union));
    let initial_binding_revision = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resident_binding_revision();

    app.world_mut().entity_mut(child_b).remove::<Mesh3d>();
    app.update();

    assert_eq!(
        app.world()
            .resource::<SceneAnchorIndex>()
            .resident_binding_revision(),
        initial_binding_revision,
        "mesh removal test must exercise invalidation without binding revision change"
    );
    let state = app.world().resource::<SectionBoxState>();
    assert!(!state.visible);
    assert_eq!(state.bounds, None);
    assert_eq!(state.transform, Transform::IDENTITY);
    assert_eq!(state.clip_planes, SectionBoxClipPlanes::default());

    app.world_mut()
        .entity_mut(child_b)
        .insert(Mesh3d::default());
    app.update();

    let state = app.world().resource::<SectionBoxState>();
    assert!(state.visible);
    assert_eq!(state.bounds, Some(expected_union));
}

#[test]
fn active_contextual_section_clears_on_unsupported_marker_insertion() {
    use bevy::mesh::skinning::SkinnedMesh;

    let (mut app, parent_anchor, _, _, child_b) =
        build_parent_with_two_children_app(true, false, true);
    let mut settings = ViewerSettingsState::default();
    settings.set_section_box_enabled(true);
    let mut state = SectionBoxState::default();
    state.set_context_targets(vec![parent_anchor], 0);
    app.insert_resource(settings)
        .insert_resource(SelectedTargets::default())
        .insert_resource(state)
        .add_systems(Update, sync_section_box_state);
    app.update();

    assert!(app.world().resource::<SectionBoxState>().visible);
    let initial_binding_revision = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resident_binding_revision();

    app.world_mut()
        .entity_mut(child_b)
        .insert(SkinnedMesh::default());
    app.update();

    assert_eq!(
        app.world()
            .resource::<SceneAnchorIndex>()
            .resident_binding_revision(),
        initial_binding_revision,
        "unsupported marker test must exercise invalidation without binding revision change"
    );
    let state = app.world().resource::<SectionBoxState>();
    assert!(!state.visible);
    assert_eq!(state.bounds, None);
    assert_eq!(state.transform, Transform::IDENTITY);
    assert_eq!(state.clip_planes, SectionBoxClipPlanes::default());

    // Removing the unsupported marker without changing binding revision must
    // recover the complete contextual section union.
    app.world_mut().entity_mut(child_b).remove::<SkinnedMesh>();
    app.update();

    let state = app.world().resource::<SectionBoxState>();
    assert!(state.visible);
    assert_eq!(
        state.bounds,
        Some(bounds(
            Vec3::new(0.0, -2.0, -3.0),
            Vec3::new(12.0, 3.0, 5.0),
        ))
    );
}

#[test]
fn fit_transform_keeps_coplanar_faces_across_scales_and_planar_quads() {
    let cases = [
        (
            bounds(Vec3::new(-4.8, 0.0, -3.6), Vec3::new(4.8, 4.8, 3.6)),
            Vec3::new(0.01, 0.004, 0.01),
        ),
        (
            bounds(
                Vec3::new(21.241_692, 2.401, -10.649_555),
                Vec3::new(21.438_322, 2.42, -10.428_367),
            ),
            Vec3::splat(0.001),
        ),
        (
            bounds(
                Vec3::new(500.0, 2.31, -500.0),
                Vec3::new(500.1, 2.41, -499.9),
            ),
            Vec3::new(0.006, 0.001, 0.006),
        ),
        (
            bounds(
                Vec3::new(5_000.0, 2.31, -3_000.0),
                Vec3::new(5_000.2, 2.42, -2_999.8),
            ),
            Vec3::new(0.05, 0.001, 0.03),
        ),
        (
            bounds(
                Vec3::new(21.241_692, 2.42, -10.649_555),
                Vec3::new(21.438_322, 2.42, -10.428_367),
            ),
            Vec3::splat(face::MIN_SECTION_BOX_THICKNESS + 1.0e-5),
        ),
        (
            bounds(
                Vec3::new(500.0, 500.0, -500.0),
                Vec3::new(500.2, 500.0, -499.8),
            ),
            Vec3::splat(0.006),
        ),
    ];

    for (fitted, max_total_clearance) in cases {
        let transform = fit_transform(fitted);
        let planes = SectionBoxClipPlanes::from_bounds(fitted);
        assert_fitted_encloses_with_bounded_clearance(
            fitted,
            transform,
            &planes,
            max_total_clearance,
        );
    }
}

#[test]
fn sync_section_box_state_preserves_exact_bounds_while_padding_fit_transform() {
    use viewport_protocol::SelectionReadModel;

    let exact_min = Vec3::new(21.241_692, 2.311_925, -10.649_555);
    let exact_max = Vec3::new(21.438_322, 2.42, -10.428_367);
    let expected_bounds = bounds(exact_min, exact_max);

    let mut app = App::new();
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            GlobalTransform::IDENTITY,
            UsdLocalExtent {
                min: exact_min.to_array(),
                max: exact_max.to_array(),
            },
        ))
        .id();
    let anchor = SceneAnchor::active_session("/World/MountingPlate");
    let mut settings = ViewerSettingsState::default();
    settings.set_section_box_enabled(true);
    let mut selection = SelectedTargets::default();
    selection
        .replace(SelectionReadModel {
            primary: Some(anchor.clone()),
            targets: vec![anchor.clone()],
        })
        .expect("valid selection");

    app.insert_resource(settings)
        .insert_resource(selection)
        .insert_resource(SceneAnchorIndex::from_test_entity(anchor, entity))
        .init_resource::<SectionBoxState>()
        .add_systems(Update, sync_section_box_state);
    app.update();

    let state = app.world().resource::<SectionBoxState>();
    assert!(state.visible);
    assert_eq!(state.bounds, Some(expected_bounds));
    assert_fitted_encloses_with_bounded_clearance(
        expected_bounds,
        state.transform,
        &state.clip_planes,
        Vec3::splat(0.001),
    );
}
