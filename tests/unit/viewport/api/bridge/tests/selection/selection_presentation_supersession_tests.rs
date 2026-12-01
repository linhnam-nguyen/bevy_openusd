//! Presentation reconciliation regressions kept separate from traversal and
//! topology boundedness fixtures so each test module stays within OR8's
//! handwritten Rust source-size gate.

use super::*;
use crate::viewport::rendering::scene::SelectionOutline;
use bevy::mesh::MeshTag;

#[test]
fn superseded_outline_restarts_after_swap_remove_and_updates_every_live_entity() {
    const COUNT: usize = 1_000;
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<SelectedTargets>()
        .init_resource::<ViewerSettingsState>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SelectionPresentationPolicy>()
        .init_resource::<crate::viewport::rendering::scene::SelectionOutlineState>();
    register_selection_projection_observers(&mut app);
    app.add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            crate::viewport::rendering::scene::sync_selection_outlines,
        )
            .chain(),
    );

    let root_path = "/World/OutlineChurn";
    let root = app.world_mut().spawn(UsdPrimRef::new(root_path)).id();
    let outside = app
        .world_mut()
        .spawn(UsdPrimRef::new("/World/Outside"))
        .id();
    let mut meshes = Vec::with_capacity(COUNT);
    for number in 0..COUNT {
        meshes.push(
            app.world_mut()
                .spawn((
                    UsdPrimRef::new(format!("{root_path}/Mesh{number:04}")),
                    Mesh3d(Handle::<Mesh>::default()),
                    ChildOf(root),
                ))
                .id(),
        );
    }

    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entity(anchor(root_path), root);
    app.update();
    select(&mut app, anchor(root_path));
    loop {
        app.update();
        let projection_pending = app
            .world()
            .resource::<SelectedRenderableProjection>()
            .is_pending();
        let outline_pending = app
            .world()
            .resource::<crate::viewport::rendering::scene::SelectionOutlineState>()
            .is_pending();
        if !projection_pending && !outline_pending {
            break;
        }
    }

    let original_mesh_tag = MeshTag::new(123);
    let removed = meshes[0];
    app.world_mut()
        .entity_mut(removed)
        .insert(original_mesh_tag.clone());
    // Reconcile the membership after disabling and re-enabling the boundary.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .boundary_enabled = false;

    // One update advances only a prefix of the 1k boundary reconciliation.
    app.update();
    assert!(
        app.world()
            .resource::<crate::viewport::rendering::scene::SelectionOutlineState>()
            .is_pending()
    );

    // Remove an early dense-order entry while the old job is in flight. The
    // applied EntityOrder swap-removes its last member into an already-passed
    // slot, exactly the stale-cursor case from Owner Review.
    app.world_mut().entity_mut(removed).insert(ChildOf(outside));
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .boundary_enabled = true;

    for _ in 0..128 {
        app.update();
        let projection_pending = app
            .world()
            .resource::<SelectedRenderableProjection>()
            .is_pending();
        let outline_pending = app
            .world()
            .resource::<crate::viewport::rendering::scene::SelectionOutlineState>()
            .is_pending();
        if !projection_pending && !outline_pending {
            break;
        }
    }

    assert!(app.world().get::<SelectionOutline>(removed).is_none());
    assert_eq!(
        app.world().get::<MeshTag>(removed),
        Some(&original_mesh_tag)
    );
    let expected_tag = app.world().get::<MeshTag>(meshes[1]).cloned();
    assert!(expected_tag.as_ref().is_some_and(|tag| tag.value != 0));
    for entity in meshes.into_iter().skip(1) {
        assert!(app.world().get::<SelectionOutline>(entity).is_some());
        assert_eq!(app.world().get::<MeshTag>(entity), expected_tag.as_ref());
    }
}
