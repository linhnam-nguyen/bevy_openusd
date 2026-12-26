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

#[test]
fn deferred_shaded_restore_after_product_override_restores_authored_material() {
    let (mut app, entity, authored, uniform) = test_app();
    let override_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.9, 0.2, 0.2),
            ..default()
        });
    app.world_mut()
        .entity_mut(entity)
        .insert(ProjectedSourceMaterial(authored.clone()));

    // 1. Switch to UniformColor -> OriginalRenderMaterial captures authored material.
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

    // 2. Product overlay installs ProductMaterialOverride on top of UniformColor.
    app.world_mut().entity_mut(entity).insert((
        ProductMaterialOverride(override_mat.clone()),
        MeshMaterial3d(override_mat.clone()),
    ));
    app.update();

    // 3. Switch to Shaded while ProductMaterialOverride is active:
    // tint must stay intact AND OriginalRenderMaterial must be preserved as deferred restore.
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
        override_mat
    );
    assert!(
        app.world().get::<OriginalRenderMaterial>(entity).is_some(),
        "OriginalRenderMaterial must remain while ProductMaterialOverride is active"
    );

    // Idle frame while override is still active must record 0 restore scans.
    let before_idle = *app.world().resource::<RenderModeProjectionStats>();
    app.update();
    assert_eq!(
        app.world()
            .resource::<RenderModeProjectionStats>()
            .restore_scans,
        before_idle.restore_scans,
        "idle frame with only overridden entities must not record restore scans"
    );

    // 4. Product overlay exits (restores its saved base = uniform, removes override):
    // apply_render_mode must perform the deferred Shaded restore back to authored material!
    app.world_mut()
        .entity_mut(entity)
        .remove::<ProductMaterialOverride>()
        .insert(MeshMaterial3d(uniform));
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        authored,
        "deferred restore must return mesh to authored ProjectedSourceMaterial"
    );
    assert!(
        app.world().get::<OriginalRenderMaterial>(entity).is_none(),
        "OriginalRenderMaterial must be removed after deferred restore"
    );

    // Steady-state idle frame after restore records 0 restore/incremental scans.
    let after_restore = *app.world().resource::<RenderModeProjectionStats>();
    app.update();
    let after_idle = *app.world().resource::<RenderModeProjectionStats>();
    assert_eq!(after_idle.restore_scans, after_restore.restore_scans);
    assert_eq!(
        after_idle.incremental_scans,
        after_restore.incremental_scans
    );
}

#[test]
fn uniform_color_applies_to_selected_entity_when_product_override_clears() {
    let (mut app, entity, authored, uniform) = test_app();
    let override_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.2, 0.8, 0.2),
            ..default()
        });
    let selection_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.1, 0.4, 0.9),
            ..default()
        });
    app.world_mut()
        .entity_mut(entity)
        .insert(ProjectedSourceMaterial(authored.clone()));

    // 1. Shaded active -> enter product override + select entity.
    app.world_mut().entity_mut(entity).insert((
        ProductMaterialOverride(override_mat.clone()),
        SelectionBaseMaterial(override_mat.clone()),
        MeshMaterial3d(selection_mat.clone()),
    ));
    app.update();

    // 2. Switch to UniformColor while product override is active -> tint & selection untouched.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    app.update();
    assert_eq!(
        app.world().get::<SelectionBaseMaterial>(entity).unwrap().0,
        override_mat
    );
    assert!(app.world().get::<OriginalRenderMaterial>(entity).is_none());

    // 3. Product override exits while entity is still selected (overlay restores
    // SelectionBaseMaterial = authored without touching MeshMaterial3d):
    // apply_render_mode must observe RemovedComponents<ProductMaterialOverride>
    // and rebind SelectionBaseMaterial to UniformColor + attach OriginalRenderMaterial!
    app.world_mut()
        .entity_mut(entity)
        .remove::<ProductMaterialOverride>()
        .insert(SelectionBaseMaterial(authored.clone()));
    app.update();
    assert_eq!(
        app.world().get::<SelectionBaseMaterial>(entity).unwrap().0,
        uniform,
        "clearing ProductMaterialOverride in UniformColor must bind uniform variant on SelectionBaseMaterial"
    );
    assert!(
        app.world().get::<OriginalRenderMaterial>(entity).is_some(),
        "OriginalRenderMaterial must be recorded for later Shaded restore"
    );

    // 4. Deselect (restore MeshMaterial3d from SelectionBaseMaterial) -> stays UniformColor!
    let base = app
        .world()
        .get::<SelectionBaseMaterial>(entity)
        .unwrap()
        .0
        .clone();
    app.world_mut()
        .entity_mut(entity)
        .remove::<SelectionBaseMaterial>()
        .insert(MeshMaterial3d(base));
    app.update();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        uniform
    );

    // 5. Switch back to Shaded -> authored material restored cleanly.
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

    // Steady-state idle frame records 0 scans.
    let before_idle = *app.world().resource::<RenderModeProjectionStats>();
    app.update();
    let after_idle = *app.world().resource::<RenderModeProjectionStats>();
    assert_eq!(after_idle.restore_scans, before_idle.restore_scans);
    assert_eq!(after_idle.incremental_scans, before_idle.incremental_scans);
}
