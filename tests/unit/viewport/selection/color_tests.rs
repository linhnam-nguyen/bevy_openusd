use super::*;
use viewport_protocol::SelectionPresentationSettings;

#[test]
fn selection_color_preserves_rgb_channels() {
    let color = color_from_rgb8(ColorRgb8::new(0x34, 0xA0, 0xF2));
    assert_eq!(color.to_srgba().to_u8_array(), [0x34, 0xA0, 0xF2, 0xFF]);
}

#[test]
fn default_selection_color_override_is_disabled_but_has_documented_color() {
    let settings = SelectionPresentationSettings::default();
    assert!(!settings.color_change_enabled);
    assert_eq!(
        color_from_rgb8(settings.selection_color)
            .to_srgba()
            .to_u8_array(),
        [0x38, 0xBD, 0xF8, 0xFF]
    );
}

#[test]
fn selection_color_has_priority_over_hover_color() {
    assert_eq!(
        presentation_owner(true, true),
        Some(PresentationOwner::Selection)
    );
    assert_eq!(
        presentation_owner(false, true),
        Some(PresentationOwner::Hover)
    );
}

#[test]
fn repeated_color_restoration_retires_dense_order_in_every_build_profile() {
    use crate::viewport::navigation::selection::{
        register_selection_projection_observers, sync_selected_renderable_projection,
    };
    use viewport_protocol::SelectionReadModel;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<SelectedTargets>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SelectionColorOverrideState>()
        .init_resource::<ViewerSettingsState>()
        .init_resource::<HoveredTarget>();
    register_selection_projection_observers(&mut app);
    app.add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            sync_selection_color_overrides,
        )
            .chain(),
    );
    let (original, tint) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial::default()),
        )
    };
    app.insert_resource(SelectionColorMaterial(tint.clone()))
        .insert_resource(HoverColorMaterial(Handle::default()));
    let root = app.world_mut().spawn_empty().id();
    let mesh = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            MeshMaterial3d(original.clone()),
            ChildOf(root),
        ))
        .id();
    let group = SceneAnchor::active_session("/World/Color");
    app.world_mut()
        .insert_resource(SceneAnchorIndex::from_test_entity(group.clone(), root));
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(group.clone()),
            targets: vec![group],
        })
        .expect("select mesh");
    for _ in 0..3 {
        app.world_mut()
            .resource_mut::<ViewerSettingsState>()
            .0
            .selection
            .color_change_enabled = true;
        app.update();
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert_eq!(state.applied_owners.len(), 1);
        assert_eq!(state.applied_order.len(), 1);
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(mesh)
                .unwrap()
                .0,
            tint
        );
        app.world_mut()
            .resource_mut::<ViewerSettingsState>()
            .0
            .selection
            .color_change_enabled = false;
        app.update();
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert!(state.applied_owners.is_empty());
        assert_eq!(
            state.applied_order.len(),
            0,
            "cleanup must execute without debug assertions"
        );
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(mesh)
                .unwrap()
                .0,
            original
        );
    }
}
