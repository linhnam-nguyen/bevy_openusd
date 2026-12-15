use super::test_support::RenderModeProjectionStats;
use super::*;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use usd_bevy::UsdPrimRef;

#[test]
fn uniform_projection_restores_latest_source_with_face_and_alpha_policy() {
    let (mut app, entity, _, _) = test_app();
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            double_sided: true,
            cull_mode: None,
            alpha_mode: AlphaMode::Mask(0.4),
            ..default()
        });
    app.world_mut().entity_mut(entity).insert((
        ProjectedSourceMaterial(source.clone()),
        MeshMaterial3d(source),
    ));
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();
    let handle = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0;
    let variant = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(handle)
        .unwrap();
    assert!(variant.double_sided);
    assert_eq!(variant.cull_mode, None);
    assert_eq!(variant.alpha_mode, AlphaMode::Mask(0.4));
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.world_mut().entity_mut(entity).insert((
        ProjectedSourceMaterial(replacement.clone()),
        MeshMaterial3d(replacement.clone()),
    ));
    app.update();
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        replacement
    );
}

fn test_app() -> (
    App,
    Entity,
    Handle<StandardMaterial>,
    Handle<StandardMaterial>,
) {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .insert_resource(DisplayToggles::default())
        .insert_resource(RenderModeProjectionState::default())
        .insert_resource(RenderModeProjectionStats::default())
        .insert_resource(UniformRenderMaterial(Handle::default()))
        .add_systems(Update, test_support::apply_render_mode_counted);

    let authored = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let uniform = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: UNIFORM_COLOR,
            perceptual_roughness: 1.0,
            ..default()
        });
    app.world_mut()
        .insert_resource(UniformRenderMaterial(uniform.clone()));
    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Triangle"),
            MeshMaterial3d(authored.clone()),
        ))
        .id();

    (app, entity, authored, uniform)
}

#[test]
fn render_mode_scans_only_on_transitions_and_new_uniform_meshes() {
    let (mut app, _, _, uniform) = test_app();

    app.update();
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .full_transition_scans,
        0
    );

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .full_transition_scans,
        1
    );

    app.update();
    let before_idle_uniform = *app.world().resource::<RenderModeProjectionStats>();
    app.update();
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .full_transition_scans,
        before_idle_uniform.full_transition_scans
    );
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .incremental_scans,
        before_idle_uniform.incremental_scans
    );

    let new_material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let new_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/NewTriangle"),
            MeshMaterial3d(new_material),
        ))
        .id();
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(new_entity)
            .unwrap()
            .0,
        uniform
    );
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .full_transition_scans,
        before_idle_uniform.full_transition_scans
    );

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();
    let before_idle_shaded = *app.world().resource::<RenderModeProjectionStats>();
    app.update();
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .restore_scans,
        before_idle_shaded.restore_scans
    );
}

#[test]
fn uniform_color_rebinds_and_shaded_restores_each_authored_material() {
    let (mut app, entity, authored, uniform) = test_app();

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();

    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        uniform
    );
    assert!(app.world().get::<OriginalRenderMaterial>(entity).is_some());

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();

    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        authored
    );
    assert!(app.world().get::<OriginalRenderMaterial>(entity).is_none());
}

#[test]
fn uniform_color_tracks_material_route_changes_before_restoring() {
    let (mut app, entity, _, uniform) = test_app();
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();
    app.world_mut()
        .get_mut::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0 = replacement.clone();
    app.update();

    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        uniform
    );

    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::Shaded;
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        replacement
    );
}
