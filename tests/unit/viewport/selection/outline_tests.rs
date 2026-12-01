use super::*;
use crate::viewport::navigation::selection::{
    HoverColorMaterial, HoveredTarget, SelectionColorMaterial, SelectionColorOverrideState,
    register_selection_projection_observers, sync_selected_renderable_projection,
    sync_selection_color_overrides,
};
use viewport_protocol::{SelectionPresentationSettings, SelectionReadModel};

#[path = "outline_gpu_tests.rs"]
mod gpu;

#[test]
fn selection_outline_color_preserves_rgb_channels() {
    let color = color_from_rgb8(ColorRgb8::new(0x12, 0x80, 0xF0));
    assert_eq!(color.to_srgba().to_u8_array(), [0x12, 0x80, 0xF0, 0xFF]);
}

#[test]
fn default_selection_boundary_uses_the_documented_width() {
    let settings = SelectionPresentationSettings::default();
    assert!(settings.boundary_enabled);
    assert_eq!(SELECTION_OUTLINE_WIDTH, 3.0);
}

#[test]
fn mask_memberships_share_ids_only_for_equal_sets_and_recycle_after_last_mesh() {
    let mut state = SelectionOutlineState::default();
    let (parent, parent_membership) = state.admit_membership(vec![1]).expect("parent membership");
    let (same_parent, _) = state.admit_membership(vec![1]).expect("same group");
    let (nested, nested_membership) = state
        .admit_membership(vec![1, 2])
        .expect("nested membership");
    let (adjacent, _) = state
        .admit_membership(vec![3])
        .expect("adjacent membership");
    assert_eq!(parent, same_parent);
    assert_ne!(parent, nested);
    assert_ne!(nested, adjacent);
    assert_ne!(parent, adjacent);

    state.retire_membership(&parent_membership);
    assert!(!state.free_membership_ids.contains(&parent));
    state.retire_membership(&parent_membership);
    assert!(state.free_membership_ids.contains(&parent));
    assert_eq!(state.memberships[nested_membership.as_ref()].id, nested);
    let (replacement, _) = state
        .admit_membership(vec![4])
        .expect("replacement membership");
    assert_eq!(replacement, parent);
}

#[test]
fn unsupported_member_colors_its_group_only_while_boundary_is_requested() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<SelectedTargets>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SelectionBoundaryFallback>()
        .init_resource::<SelectionColorOverrideState>()
        .init_resource::<ViewerSettingsState>()
        .init_resource::<HoveredTarget>();
    register_selection_projection_observers(&mut app);
    app.add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            sync_selection_boundary_fallback,
            sync_selection_color_overrides,
        )
            .chain(),
    );

    let (opaque, blended, highlight) = {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            materials.add(StandardMaterial::default()),
            materials.add(StandardMaterial {
                alpha_mode: AlphaMode::Blend,
                ..default()
            }),
            materials.add(StandardMaterial::default()),
        )
    };
    app.insert_resource(SelectionColorMaterial(highlight.clone()))
        .insert_resource(HoverColorMaterial(Handle::default()));
    let world = app.world_mut();
    let root = world.spawn_empty().id();
    let first = world
        .spawn((
            Mesh3d::default(),
            MeshMaterial3d(opaque.clone()),
            ChildOf(root),
        ))
        .id();
    let second = world
        .spawn((
            Mesh3d::default(),
            MeshMaterial3d(blended.clone()),
            ChildOf(root),
        ))
        .id();
    let group = SceneAnchor::active_session("/World/Group");
    world.insert_resource(SceneAnchorIndex::from_test_entity(group.clone(), root));
    world
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(group.clone()),
            targets: vec![group],
        })
        .expect("select fixture group");

    app.update();
    for entity in [first, second] {
        let material = app
            .world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .expect("mesh material");
        assert_eq!(material.0, highlight);
    }
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .boundary_enabled = false;
    app.update();
    for (entity, expected) in [(first, opaque), (second, blended)] {
        let material = app
            .world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .expect("mesh material");
        assert_eq!(material.0, expected);
    }
}

#[test]
fn renderer_readiness_is_request_bound_and_overflow_is_not_admitted() {
    use super::coverage::{
        CoverageKey, CoverageState, CoverageView, MAX_GROUPS, SelectionOutlineCoverage, group_bit,
    };

    let key = CoverageKey {
        selection: 2,
        projection: 4,
        scene: (6, 8),
        views: vec![CoverageView {
            entity: Entity::PLACEHOLDER,
            target: None,
            samples: 1,
            size: Some(UVec2::new(640, 480)),
            origin: UVec2::ZERO,
            internal_size: None,
            scale_bits: 1.0f32.to_bits(),
        }],
        normal_color: false,
    };
    let groups = (0..MAX_GROUPS + 1)
        .map(|i| SceneAnchor::active_session(&format!("/World/G{i}")))
        .collect::<Vec<_>>();
    let mailbox = SelectionOutlineCoverage::default();
    let mut state = CoverageState::default();
    state.reconcile(key.clone(), groups.clone(), Some(&mailbox));
    let first = state.request.clone().expect("current request");
    assert_eq!(first.groups.len(), MAX_GROUPS);
    assert_eq!(state.accepted, 0, "pending groups must use color");
    mailbox.publish(&first, first.all() & !group_bit(1));
    state.reconcile(key.clone(), groups.clone(), Some(&mailbox));
    assert!(state.accepts(&groups[0]));
    assert!(
        !state.accepts(&groups[1]),
        "incomplete group must use color"
    );
    assert!(
        !state.accepts(&groups[MAX_GROUPS]),
        "over-budget group must use color"
    );
    let mut replacement = key.clone();
    replacement.projection += 1;
    state.reconcile(replacement.clone(), groups.clone(), Some(&mailbox));
    let second = state.request.clone().expect("new projection request");
    assert_ne!(first.epoch, second.epoch);
    assert_eq!(state.accepted, 0);
    mailbox.publish(&second, second.all());
    mailbox.publish(&first, 0); // late obsolete renderer frame
    state.reconcile(replacement.clone(), groups.clone(), Some(&mailbox));
    assert_eq!(state.accepted, second.all());
    mailbox.publish(&second, second.all() & !group_bit(0));
    state.reconcile(replacement.clone(), groups.clone(), Some(&mailbox));
    assert!(!state.accepts(&groups[0]));
    mailbox.publish(&second, second.all());
    for _ in 0..10 {
        // repeated application ticks are not new render frames
        state.reconcile(replacement.clone(), groups.clone(), Some(&mailbox));
    }
    assert!(!state.accepts(&groups[0]));
    for _ in 0..4 {
        mailbox.publish(&second, second.all());
        state.reconcile(replacement.clone(), groups.clone(), Some(&mailbox));
    }
    assert!(
        state.accepts(&groups[0]),
        "successful current probes allow recovery"
    );
    state.reconcile(replacement.clone(), Vec::new(), Some(&mailbox));
    assert!(state.request.is_none());
    state.reconcile(replacement, groups, Some(&mailbox));
    assert_eq!(
        state.accepted, 0,
        "reenable must not reuse a retired request"
    );
}

#[test]
fn separate_pass_ranges_include_every_nested_member_and_no_other_group() {
    use super::coverage::{group_bit, group_ranges};
    let parent = group_bit(0);
    let child = group_bit(1);
    let neighbor = group_bit(2);
    let items = [parent, parent | child, neighbor, parent | child, neighbor];
    assert_eq!(group_ranges(items.into_iter(), parent), vec![0..2, 3..4]);
    assert_eq!(group_ranges(items.into_iter(), child), vec![1..2, 3..4]);
    assert_eq!(group_ranges(items.into_iter(), neighbor), vec![2..3, 4..5]);
    assert!(group_ranges(items.into_iter(), group_bit(3)).is_empty());
}

#[test]
fn forced_skin_highlight_preserves_extended_material_route_and_restores_handle() {
    use usd_bevy::ExtendedSkinMaterial;
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<Assets<ExtendedSkinMaterial>>()
        .init_resource::<SelectedTargets>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SelectionBoundaryFallback>()
        .init_resource::<ViewerSettingsState>();
    register_selection_projection_observers(&mut app);
    app.add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            sync_selection_boundary_fallback,
            sync_skin_selection_color_overrides,
        )
            .chain(),
    );
    let original = app
        .world_mut()
        .resource_mut::<Assets<ExtendedSkinMaterial>>()
        .add(ExtendedSkinMaterial {
            base: StandardMaterial {
                alpha_mode: AlphaMode::Blend,
                ..default()
            },
            extension: Default::default(),
        });
    let root = app.world_mut().spawn_empty().id();
    let mesh = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            MeshMaterial3d(original.clone()),
            ChildOf(root),
        ))
        .id();
    let group = SceneAnchor::active_session("/World/Skin");
    app.world_mut()
        .insert_resource(SceneAnchorIndex::from_test_entity(group.clone(), root));
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(group.clone()),
            targets: vec![group],
        })
        .expect("select skin");
    app.update();
    let tint = app
        .world()
        .get::<MeshMaterial3d<ExtendedSkinMaterial>>(mesh)
        .expect("skin route")
        .0
        .clone();
    assert_ne!(tint, original);
    let assets = app.world().resource::<Assets<ExtendedSkinMaterial>>();
    let color = app
        .world()
        .resource::<ViewerSettingsState>()
        .selection()
        .selection_color;
    assert_eq!(
        assets.get(&tint).expect("tint").base.base_color,
        color_from_rgb8(color)
    );
    assert_eq!(
        assets.get(&original).expect("source").base.alpha_mode,
        AlphaMode::Blend
    );
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .boundary_enabled = false;
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<ExtendedSkinMaterial>>(mesh)
            .expect("skin route")
            .0,
        original
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(mesh)
            .is_none()
    );
}
