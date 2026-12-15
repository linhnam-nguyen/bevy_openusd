use bevy::asset::AssetPlugin;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};

use super::*;
use crate::api::ViewerSettingsState;
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::visualization::DisplayToggles;
use crate::viewport::rendering::scene::{HoveredTarget, SectionBoxState};

fn clipping_test_app() -> App {
    let mut app = App::new();
    let mut section_box = SectionBoxState::default();
    section_box.enabled = true;
    section_box.visible = true;
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .insert_resource(section_box)
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .add_systems(Update, sync_section_box_clipping);
    register_surface_observers(&mut app);
    app
}

#[test]
fn clip_uniform_uses_one_shared_box_space_transform() {
    let transform =
        Transform::from_translation(Vec3::new(2.0, 3.0, 4.0)).with_scale(Vec3::splat(8.0));
    let uniform = SectionClipUniform {
        world_to_box: transform.to_matrix().inverse(),
        enabled: 1,
        _padding: Vec3::ZERO,
    };

    assert_eq!(uniform.enabled, 1);
    assert!(
        uniform
            .world_to_box
            .transform_point3(transform.translation)
            .abs_diff_eq(Vec3::ZERO, 0.0001)
    );
    let clip = SectionClipExtension {
        clip: uniform,
        ..Default::default()
    };
    assert!(clip.keeps_world_point(transform.translation));
    assert!(clip.keeps_world_point(transform.translation + 4.0 * Vec3::X));
    assert!(!clip.keeps_world_point(transform.translation + 4.01 * Vec3::X));
}

#[test]
fn extension_keeps_the_standard_material_as_the_base_route() {
    let mut app = clipping_test_app();
    register_embedded_shaders(&mut app);
    app.update();

    let shaders = app.world().resource::<Assets<Shader>>();
    assert!(
        shaders.get(&SECTION_CLIP_SHADER_HANDLE).is_some(),
        "section_box_clipping.wesl must register as an internal Shader asset"
    );
    assert!(
        shaders.get(&SECTION_CLIP_PREPASS_SHADER_HANDLE).is_some(),
        "section_box_clipping_prepass.wesl must register as an internal Shader asset"
    );
    assert!(matches!(
        SectionClipExtension::fragment_shader(),
        ShaderRef::Handle(ref handle) if handle == &SECTION_CLIP_SHADER_HANDLE
    ));
    assert!(matches!(
        SectionClipExtension::prepass_fragment_shader(),
        ShaderRef::Handle(ref handle) if handle == &SECTION_CLIP_PREPASS_SHADER_HANDLE
    ));
    assert!(matches!(
        SectionClipExtension::deferred_fragment_shader(),
        ShaderRef::Handle(ref handle) if handle == &SECTION_CLIP_SHADER_HANDLE
    ));

    let base = StandardMaterial {
        base_color: Color::srgb(0.2, 0.4, 0.8),
        perceptual_roughness: 0.35,
        ..default()
    };
    let extended = ExtendedMaterial {
        base: base.clone(),
        extension: SectionClipExtension::default(),
    };

    assert_eq!(extended.base.base_color, base.base_color);
    assert_eq!(
        extended.base.perceptual_roughness,
        base.perceptual_roughness
    );
}

#[test]
fn composition_preserves_uniform_and_selection_routes() {
    let mut materials = Assets::<StandardMaterial>::default();
    let authored = materials.add(StandardMaterial::default());
    let uniform = materials.add(StandardMaterial::default());
    let selection = materials.add(StandardMaterial::default());
    let original = OriginalRenderMaterial(authored.clone());
    let selection_base = SelectionBaseMaterial(uniform.clone());

    let composed = support::compose_clipped_route(
        selection.clone(),
        Some(&original),
        Some(&selection_base),
        true,
        true,
        Some(&selection),
        true,
        false,
        None,
        false,
        RenderMode::UniformColor,
        Some(&uniform),
    );

    assert_eq!(composed.route, selection);
    assert_eq!(composed.original, Some(authored));
    assert_eq!(composed.selection_base, Some(uniform));
    assert!(composed.selection_override);
}

#[test]
fn composition_restores_authored_route_after_shaded_selection_release() {
    let mut materials = Assets::<StandardMaterial>::default();
    let authored = materials.add(StandardMaterial::default());
    let selection = materials.add(StandardMaterial::default());
    let original = OriginalRenderMaterial(authored.clone());
    let selection_base = SelectionBaseMaterial(authored.clone());

    let composed = support::compose_clipped_route(
        selection,
        Some(&original),
        Some(&selection_base),
        true,
        false,
        None,
        false,
        false,
        None,
        false,
        RenderMode::Shaded,
        None,
    );

    assert_eq!(composed.route, authored);
    assert_eq!(composed.original, None);
    assert_eq!(composed.selection_base, None);
    assert!(!composed.selection_override);
}

#[test]
fn stale_uniform_route_is_reconciled_before_shaded_clip_removal() {
    let mut materials = Assets::<StandardMaterial>::default();
    let authored = materials.add(StandardMaterial::default());
    let stale_uniform = materials.add(StandardMaterial::default());
    let original = OriginalRenderMaterial(authored.clone());

    let composed = support::compose_clipped_route(
        stale_uniform,
        Some(&original),
        None,
        false,
        false,
        None,
        false,
        false,
        None,
        false,
        RenderMode::Shaded,
        None,
    );

    assert_eq!(composed.route, authored);
    assert_eq!(composed.original, None);
    assert_eq!(composed.selection_base, None);
    assert!(!composed.selection_override);
}

#[test]
fn successful_clip_clears_recovered_unsupported_diagnostic() {
    let mut app = clipping_test_app();
    let entity = app.world_mut().spawn(Mesh3d(Handle::default())).id();
    app.world_mut()
        .resource_mut::<SectionClipProjectionState>()
        .selected_meshes
        .insert(entity);
    let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
    projection.last_targets = Some(Vec::new());
    projection.last_scene_revision = Some(0);

    app.update();
    assert!(
        app.world()
            .resource::<SectionClipDiagnostics>()
            .unsupported_entities
            .contains(&entity)
    );

    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.world_mut()
        .entity_mut(entity)
        .insert(MeshMaterial3d(material));
    app.world_mut().resource_mut::<SectionBoxState>().revision = 1;
    app.update();

    let diagnostics = app.world().resource::<SectionClipDiagnostics>();
    assert!(!diagnostics.unsupported_entities.contains(&entity));
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_some()
    );
}

#[test]
fn successful_clip_clears_recovered_missing_material_diagnostic() {
    let mut app = clipping_test_app();
    let missing_material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .reserve_handle();
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(missing_material.clone()),
        ))
        .id();
    app.world_mut()
        .resource_mut::<SectionClipProjectionState>()
        .selected_meshes
        .insert(entity);
    let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
    projection.last_targets = Some(Vec::new());
    projection.last_scene_revision = Some(0);

    app.update();
    assert!(
        app.world()
            .resource::<SectionClipDiagnostics>()
            .missing_material_entities
            .contains(&entity)
    );

    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .insert(missing_material.id(), StandardMaterial::default())
        .expect("reserved material handle must accept its first asset");
    app.world_mut().resource_mut::<SectionBoxState>().revision = 1;
    app.update();

    let diagnostics = app.world().resource::<SectionClipDiagnostics>();
    assert!(!diagnostics.missing_material_entities.contains(&entity));
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_some()
    );
}

#[test]
fn clipping_keeps_presentation_updates_bounded_and_plane_updates_atomic() {
    use crate::viewport::navigation::selection::SelectionColorMaterial;

    let mut app = clipping_test_app();
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = false;
    let (authored, tint) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let authored = assets.add(StandardMaterial::default());
        let tint = assets.add(StandardMaterial {
            base_color: Color::srgb(0.1, 0.2, 0.3),
            ..default()
        });
        (authored, tint)
    };
    app.insert_resource(SelectionColorMaterial(tint));
    let entities: Vec<_> = (0..1280)
        .map(|_| {
            app.world_mut()
                .spawn((Mesh3d(Handle::default()), MeshMaterial3d(authored.clone())))
                .id()
        })
        .collect();
    {
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.selected_meshes.extend(entities.iter().copied());
        projection.last_targets = Some(Vec::new());
        projection.last_scene_revision = Some(0);
    }
    app.update();
    app.update();
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .clipped_entities
            .len(),
        1280
    );
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = true;
    app.update();
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert_eq!(projection.pick_revision(), revision);
    let tinted = entities
        .iter()
        .filter(|entity| {
            let world = app.world();
            world
                .get::<MeshMaterial3d<SectionClipMaterial>>(**entity)
                .and_then(|material| {
                    world
                        .resource::<Assets<SectionClipMaterial>>()
                        .get(&material.0)
                })
                .is_some_and(|material| material.extension.surface.tint_enabled != 0)
        })
        .count();
    assert_eq!(tinted, 256);
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.transform.translation = Vec3::X;
        section.revision += 1;
    }
    app.update();
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.pending.is_empty());
    assert_eq!(projection.pick_revision(), revision + 1);
    assert_eq!(projection.clipped_entities.len(), 1280);
}

#[test]
fn missing_replacement_material_recovers_without_reselection() {
    let mut app = clipping_test_app();
    let (initial, missing) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let initial = assets.add(StandardMaterial::default());
        (initial, assets.reserve_handle())
    };
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(initial.clone()),
            ProjectedSourceMaterial(initial),
        ))
        .id();
    {
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.selected_meshes.insert(entity);
        projection.last_targets = Some(Vec::new());
        projection.last_scene_revision = Some(0);
    }
    app.update();
    app.update();
    let old = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
        .unwrap()
        .0
        .clone();
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    app.world_mut()
        .entity_mut(entity)
        .insert(ProjectedSourceMaterial(missing.clone()));
    app.update();
    let recovery = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
        .unwrap()
        .0
        .clone();
    assert_ne!(recovery, old);
    for _ in 0..3 {
        app.update();
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
                .unwrap()
                .0,
            recovery
        );
        assert_eq!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .pick_revision(),
            revision
        );
    }
    let expected = Color::srgb(0.7, 0.3, 0.2);
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .insert(
            missing.id(),
            StandardMaterial {
                base_color: expected,
                ..default()
            },
        )
        .unwrap();
    for _ in 0..4 {
        app.update();
    }
    let world = app.world();
    let wrapped = world
        .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
        .unwrap();
    assert_ne!(wrapped.0, recovery);
    let material = world
        .resource::<Assets<SectionClipMaterial>>()
        .get(&wrapped.0)
        .unwrap();
    assert_eq!(material.base.base_color, expected);
    assert_eq!(
        world
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision
    );
    assert!(
        !world
            .resource::<SectionClipDiagnostics>()
            .missing_material_entities
            .contains(&entity)
    );
}

#[test]
fn despawn_and_stage_change_release_logical_variant_users() {
    use crate::viewport::stage::StageInfo;

    let mut app = clipping_test_app();
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..default()
    });
    let authored = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entities: Vec<_> = (0..2)
        .map(|_| {
            app.world_mut()
                .spawn((Mesh3d(Handle::default()), MeshMaterial3d(authored.clone())))
                .id()
        })
        .collect();
    {
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.last_stage_generation = Some(1);
        projection.last_targets = Some(Vec::new());
        projection.last_scene_revision = Some(0);
        projection.selected_meshes.extend(entities.iter().copied());
    }
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .active_materials
            .len(),
        2
    );
    app.world_mut().entity_mut(entities[0]).despawn();
    app.update();
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert_eq!(projection.active_materials.len(), 1);
    assert_eq!(
        projection
            .active_variant_users
            .values()
            .copied()
            .sum::<usize>(),
        1
    );
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.update();
    app.update();
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.active_materials.is_empty());
    assert!(projection.active_variant_users.is_empty());
    assert!(projection.pending.is_empty());
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entities[1])
            .is_none()
    );
}

fn inspected_missing_source_fixture(count: usize) -> (App, Handle<StandardMaterial>, Vec<Entity>) {
    use crate::viewport::stage::StageInfo;
    use bevy::render::render_resource::Face;

    let mut app = clipping_test_app();
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..default()
    });
    app.init_resource::<InspectionTransparency>();
    app.world_mut()
        .resource_mut::<InspectionTransparency>()
        .set(1, Some(0.35))
        .unwrap();
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = false;
    let authored = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            alpha_mode: AlphaMode::Mask(0.4),
            base_color: Color::srgba(0.2, 0.4, 0.6, 0.8),
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
    let entities: Vec<_> = (0..count)
        .map(|_| {
            app.world_mut()
                .spawn((
                    Mesh3d(Handle::default()),
                    MeshMaterial3d(authored.clone()),
                    ProjectedSourceMaterial(authored.clone()),
                ))
                .id()
        })
        .collect();
    let target = SceneAnchor::active_session("/Fixture");
    app.world_mut().resource_mut::<SectionBoxState>().targets = vec![target.clone()];
    {
        // Supply the already resolved logical selection to the production
        // material system, as in the other isolated clipping fixtures.
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.last_stage_generation = Some(1);
        projection.last_targets = Some(vec![target]);
        projection.last_scene_revision = Some(0);
        projection.selected_meshes.extend(entities.iter().copied());
    }
    app.update();
    app.update();
    assert!(entities.iter().all(|entity| {
        wrapped_surface(app.world(), *entity)
            .extension
            .surface
            .inspection
            == 1
    }));
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .remove(authored.id());
    for _ in 0..3 {
        app.update();
    }
    (app, authored, entities)
}

fn wrapped_surface(world: &World, entity: Entity) -> &SectionClipMaterial {
    let handle = &world
        .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
        .unwrap()
        .0;
    world
        .resource::<Assets<SectionClipMaterial>>()
        .get(handle)
        .unwrap()
}

#[test]
fn missing_authored_asset_does_not_freeze_inspection_or_tint_intent() {
    use crate::viewport::navigation::selection::SelectionColorMaterial;
    use bevy::render::render_resource::Face;

    let (mut app, authored, entities) = inspected_missing_source_fixture(2);
    let first = entities[0];
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    assert!(
        app.world()
            .resource::<SectionClipDiagnostics>()
            .missing_material_entities
            .contains(&first)
    );
    for opacity in [None, Some(0.7), Some(0.2), None] {
        app.world_mut()
            .resource_mut::<InspectionTransparency>()
            .set(1, opacity)
            .unwrap();
        app.update();
        let surface = wrapped_surface(app.world(), first);
        assert_eq!(
            surface.extension.surface.inspection,
            u32::from(opacity.is_some())
        );
        assert_eq!(surface.extension.surface.opacity, opacity.unwrap_or(1.0));
        assert_eq!(surface.extension.clip.enabled, 1);
        assert_eq!(surface.base.alpha_mode, AlphaMode::Mask(0.4));
        assert_eq!(surface.base.cull_mode, Some(Face::Back));
        assert_eq!(surface.base.double_sided, opacity.is_some());
        assert_eq!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .pick_revision(),
            revision
        );
    }
    let tint = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .reserve_handle();
    app.insert_resource(SelectionColorMaterial(tint));
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = true;
    app.update();
    let surface = wrapped_surface(app.world(), first);
    assert_eq!(surface.extension.surface.tint_enabled, 1);
    let color = app
        .world()
        .resource::<ViewerSettingsState>()
        .selection()
        .selection_color;
    let expected =
        crate::viewport::navigation::selection::color::color_from_rgb8(color).to_linear();
    assert_eq!(
        surface.extension.surface.tint,
        Vec4::from_array(expected.to_f32_array())
    );
    assert_eq!(
        app.world().get::<ProjectedSourceMaterial>(first).unwrap().0,
        authored
    );
}

#[test]
fn deselection_during_missing_asset_restores_non_inspected_unclipped_surface_and_recovers() {
    let (mut app, authored, entities) = inspected_missing_source_fixture(1);
    let entity = entities[0];
    app.world_mut()
        .resource_mut::<SectionBoxState>()
        .targets
        .clear();
    app.update();
    let material = wrapped_surface(app.world(), entity);
    assert_eq!(material.extension.surface.inspection, 0);
    assert_eq!(material.extension.clip.enabled, 0);
    assert_eq!(material.base.alpha_mode, AlphaMode::Mask(0.4));
    assert!(!material.base.double_sided);
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    // There is no busy retry of a permanently absent source. The retained
    // representation remains only while this live renderable needs it.
    for _ in 0..8 {
        app.update();
    }
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.pending.is_empty());
    assert_eq!(projection.active_materials.len(), 1);
    assert!(projection.dependencies.waiting_key(entity).is_some());
    assert_eq!(projection.pick_revision(), revision);
    assert_eq!(
        wrapped_surface(app.world(), entity)
            .extension
            .surface
            .inspection,
        0
    );
    let latest = Color::srgb(0.8, 0.3, 0.1);
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .insert(
            authored.id(),
            StandardMaterial {
                base_color: latest,
                ..default()
            },
        )
        .unwrap();
    for _ in 0..5 {
        app.update();
    }
    let world = app.world();
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    let restored = &world
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0;
    assert_eq!(restored, &authored);
    assert_eq!(
        world
            .resource::<Assets<StandardMaterial>>()
            .get(restored)
            .unwrap()
            .base_color,
        latest
    );
    let projection = world.resource::<SectionClipProjectionState>();
    assert!(projection.active_materials.is_empty());
    assert!(projection.dependencies.waiting_key(entity).is_none());
    assert_eq!(projection.pick_revision(), revision);
}

#[test]
fn shared_missing_source_variants_do_not_mix_selection_intents() {
    let (mut app, _, entities) = inspected_missing_source_fixture(2);
    let first = entities[0];
    let second = entities[1];
    {
        // Isolate the material owner by supplying a selection membership
        // delta. The full native selection/command path has its own fixture.
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.selected_meshes.remove(&first);
        projection.pending.extend([first]);
    }
    app.update();
    let world = app.world();
    let a = world
        .get::<MeshMaterial3d<SectionClipMaterial>>(first)
        .unwrap();
    let b = world
        .get::<MeshMaterial3d<SectionClipMaterial>>(second)
        .unwrap();
    assert_ne!(a.0, b.0);
    assert_eq!(
        wrapped_surface(world, first).extension.surface.inspection,
        0
    );
    assert_eq!(wrapped_surface(world, first).extension.clip.enabled, 0);
    assert_eq!(
        wrapped_surface(world, second).extension.surface.inspection,
        1
    );
    assert_eq!(wrapped_surface(world, second).extension.clip.enabled, 1);
    let projection = world.resource::<SectionClipProjectionState>();
    assert_eq!(
        projection
            .active_variant_users
            .values()
            .copied()
            .sum::<usize>(),
        2
    );
}

#[test]
fn missing_source_representations_and_waiters_are_retired_with_stage() {
    use crate::viewport::stage::StageInfo;

    let (mut app, _, entities) = inspected_missing_source_fixture(1);
    let entity = entities[0];
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut()
        .resource_mut::<SectionBoxState>()
        .targets
        .clear();
    app.update();
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.retained_sources.is_empty());
    assert!(projection.dependencies.waiting_key(entity).is_none());
    assert!(projection.active_materials.is_empty());
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
}

#[test]
fn in_place_source_handle_mutation_is_discovered_without_insert_event() {
    let (mut app, _, entities) = inspected_missing_source_fixture(1);
    let entity = entities[0];
    let latest = Color::srgb(0.8, 0.7, 0.1);
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: latest,
            ..default()
        });
    for _ in 0..4 {
        app.update();
    }
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty()
    );
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    app.world_mut()
        .get_mut::<ProjectedSourceMaterial>(entity)
        .unwrap()
        .0 = replacement;
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(wrapped_surface(app.world(), entity).base.base_color, latest);
    assert_eq!(
        wrapped_surface(app.world(), entity)
            .extension
            .surface
            .inspection,
        1
    );
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision
    );
    assert!(
        !app.world()
            .resource::<SectionClipDiagnostics>()
            .missing_material_entities
            .contains(&entity)
    );
}

fn ordinary_surface_fixture() -> (App, Handle<StandardMaterial>, Entity) {
    let mut app = clipping_test_app();
    let original = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((Mesh3d(Handle::default()), MeshMaterial3d(original.clone())))
        .id();
    {
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.selected_meshes.insert(entity);
        projection.last_targets = Some(Vec::new());
        projection.last_scene_revision = Some(0);
    }
    for _ in 0..5 {
        app.update();
    }
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty()
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_none()
    );
    (app, original, entity)
}

#[test]
fn standard_binding_replacement_is_observed_independently() {
    let (mut app, _, entity) = ordinary_surface_fixture();
    let color = Color::srgb(0.2, 0.4, 0.6);
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: color,
            ..default()
        });
    for _ in 0..4 {
        app.update();
    }
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    // Only insertion is performed after all asset and pending notifications settle.
    app.world_mut()
        .entity_mut(entity)
        .insert(MeshMaterial3d(replacement));
    app.update();
    assert_eq!(wrapped_surface(app.world(), entity).base.base_color, color);
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_none()
    );
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision
    );
}

#[test]
fn in_place_standard_binding_mutation_wakes_existing_waiter_without_insert() {
    let mut app = clipping_test_app();
    let color = Color::srgb(0.8, 0.2, 0.3);
    let (missing, replacement) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.reserve_handle(),
            assets.add(StandardMaterial {
                base_color: color,
                ..default()
            }),
        )
    };
    let entity = app
        .world_mut()
        .spawn((Mesh3d(Handle::default()), MeshMaterial3d(missing)))
        .id();
    {
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.selected_meshes.insert(entity);
        projection.last_targets = Some(Vec::new());
        projection.last_scene_revision = Some(0);
    }
    for _ in 0..6 {
        app.update();
    }
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.pending.is_empty());
    assert!(projection.dependencies.waiting_key(entity).is_some());
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    // The existing ordinary binding has never been replaced; all asset Added
    // messages have drained. Only the in-place handle mutation can wake it.
    app.world_mut()
        .get_mut::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0 = replacement;
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(wrapped_surface(app.world(), entity).base.base_color, color);
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .dependencies
            .waiting_key(entity)
            .is_none()
    );
}

#[test]
fn in_place_asset_mutation_keeps_binding_identity_and_refreshes_surface() {
    let (mut app, authored, entity) = ordinary_surface_fixture();
    let before = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
        .unwrap()
        .0
        .clone();
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    let color = Color::srgb(0.9, 0.1, 0.2);
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&authored)
        .unwrap()
        .base_color = color;
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .unwrap()
            .0,
        before
    );
    assert_eq!(wrapped_surface(app.world(), entity).base.base_color, color);
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision
    );
}

#[test]
fn explicit_surface_claim_releases_on_external_wrapper_removal() {
    let (mut app, original, entity) = ordinary_surface_fixture();
    use usd_bevy::route::material::MaterialBindingOverride;
    assert!(
        app.world()
            .get::<MaterialBindingOverride>(entity)
            .unwrap()
            .belongs_to::<MeshMaterial3d<SectionClipMaterial>>()
    );
    // An authored rebind while the extension owns the ordinary route.
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.world_mut()
        .entity_mut(entity)
        .insert(ProjectedSourceMaterial(replacement.clone()));
    for _ in 0..4 {
        app.update();
    }
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_none()
    );
    assert_ne!(replacement, original);
    app.world_mut().resource_mut::<SectionBoxState>().enabled = false;
    app.world_mut()
        .entity_mut(entity)
        .remove::<MeshMaterial3d<SectionClipMaterial>>();
    for _ in 0..4 {
        app.update();
    }
    assert!(app.world().get::<MaterialBindingOverride>(entity).is_none());
    assert!(
        app.world()
            .get::<SectionClipUnderlyingMaterial>(entity)
            .is_none()
    );
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        replacement
    );
}

fn large_hover_fixture(count: usize) -> (App, Vec<Entity>, Vec<SceneAnchor>) {
    use crate::viewport::navigation::selection::HoverColorMaterial;
    use crate::viewport::stage::StageInfo;
    let mut app = clipping_test_app();
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..default()
    });
    app.init_resource::<InspectionTransparency>();
    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.selection.color_change_enabled = false;
        settings.0.selection.hover_color_change_enabled = true;
    }
    let (authored, hover) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial {
                base_color: Color::srgb(0.9, 0.3, 0.1),
                ..default()
            }),
        )
    };
    app.insert_resource(HoverColorMaterial(hover));
    let root = app.world_mut().spawn_empty().id();
    let a = app.world_mut().spawn(ChildOf(root)).id();
    let b = app.world_mut().spawn(ChildOf(root)).id();
    let entities: Vec<_> = (0..count)
        .map(|i| {
            app.world_mut()
                .spawn((
                    Mesh3d(Handle::default()),
                    MeshMaterial3d(authored.clone()),
                    ProjectedSourceMaterial(authored.clone()),
                    ChildOf(if i < count / 2 { a } else { b }),
                ))
                .id()
        })
        .collect();
    let anchors: Vec<_> = [
        "/Fixture",
        "/Fixture/A",
        "/Fixture/B",
        "/Fixture/A/First",
        "/Fixture/A/Second",
    ]
    .into_iter()
    .map(SceneAnchor::active_session)
    .collect();
    app.insert_resource(SceneAnchorIndex::from_test_entities(
        anchors
            .iter()
            .cloned()
            .zip([root, a, b, entities[0], entities[1]])
            .collect(),
    ));
    app.world_mut().resource_mut::<SectionBoxState>().targets = vec![anchors[0].clone()];
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .clipped_entities
            .len(),
        count
    );
    (app, entities, anchors)
}

#[test]
fn stationary_large_and_deep_hover_survives_atomic_plane_commit() {
    let (mut app, entities, anchors) = large_hover_fixture(1280);
    let root = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[0])
        .unwrap();
    // Force a resumable ancestry cursor in addition to the wide fan-out.
    let mut parent = root;
    for _ in 0..40 {
        parent = app.world_mut().spawn(ChildOf(parent)).id();
    }
    app.world_mut()
        .entity_mut(entities[0])
        .insert(ChildOf(parent));
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    for _ in 0..96 {
        app.update();
        assert_surface_work_budget(&app, false);
    }
    assert!(entities.iter().all(|entity| {
        wrapped_surface(app.world(), *entity)
            .extension
            .surface
            .tint_enabled
            != 0
    }));
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.transform.translation = Vec3::X;
        section.revision += 1;
    }
    app.update();
    assert_surface_work_budget(&app, true);
    let work = app.world().resource::<SectionClipDiagnostics>().work;
    assert!(work.deferred_hover_attempts > 0);
    let expected = app
        .world()
        .resource::<SectionBoxState>()
        .transform
        .to_matrix()
        .inverse();
    assert!(entities.iter().all(|entity| {
        wrapped_surface(app.world(), *entity)
            .extension
            .clip
            .world_to_box
            == expected
    }));
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision + 1
    );
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty(),
        "accepted geometry must retain unresolved presentation work"
    );
    // No hover, selection, material, opacity or geometric input after this point.
    for _ in 0..96 {
        app.update();
        assert_surface_work_budget(&app, false);
        assert_eq!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .pick_revision(),
            revision + 1
        );
    }
    assert!(entities.iter().all(|entity| {
        let material = wrapped_surface(app.world(), *entity);
        material.extension.surface.tint_enabled != 0
            && material.extension.clip.world_to_box == expected
    }));
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty()
    );
    app.update();
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty()
    );
}

#[test]
fn ordinary_and_clipped_hover_converge_without_competing_material_routes() {
    use crate::viewport::navigation::selection::{
        SelectedRenderableProjection, SelectedTargets, SelectionColorMaterial,
        SelectionColorOverrideState, register_selection_projection_observers,
        sync_selected_renderable_projection, sync_selection_color_overrides,
    };
    use viewport_protocol::SelectionReadModel;

    let (mut app, entities, anchors) = large_hover_fixture(1280);
    // Install the same ordered selection projection and ordinary owner used by
    // the overlay chain. Only group A is clipped; B must use the ordinary route.
    app.init_resource::<SelectedTargets>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SelectionColorOverrideState>();
    register_selection_projection_observers(&mut app);
    app.add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            sync_selection_color_overrides,
        )
            .chain()
            .before(sync_section_box_clipping),
    );
    let tint = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.insert_resource(SelectionColorMaterial(tint));
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(anchors[1].clone()),
            targets: vec![anchors[1].clone()],
        })
        .unwrap();
    app.world_mut().resource_mut::<SectionBoxState>().targets = vec![anchors[1].clone()];
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    for _ in 0..96 {
        app.update();
        let ordinary = app.world().resource::<SelectionColorOverrideState>();
        assert!(ordinary.last_affected_entities <= 256);
        assert!(ordinary.last_work.hover_steps <= 256);
        assert!(ordinary.last_work.audit_examined <= 256);
    }
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    let authored: Vec<_> = entities
        .iter()
        .map(|entity| {
            app.world()
                .get::<ProjectedSourceMaterial>(*entity)
                .unwrap()
                .0
                .clone()
        })
        .collect();
    let expected_color = crate::viewport::navigation::selection::color_from_rgb8(
        app.world()
            .resource::<ViewerSettingsState>()
            .selection()
            .hover_color,
    );
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.transform.translation = Vec3::X;
        section.revision += 1;
    }
    app.update();
    assert_surface_work_budget(&app, true);
    let expected_plane = app
        .world()
        .resource::<SectionBoxState>()
        .transform
        .to_matrix()
        .inverse();
    for _ in 0..96 {
        app.update();
        assert_surface_work_budget(&app, false);
        assert!(
            app.world()
                .resource::<SelectionColorOverrideState>()
                .last_affected_entities
                <= 256
        );
    }
    let world = app.world();
    assert_eq!(
        world
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision + 1
    );
    assert_eq!(
        world
            .resource::<SectionClipProjectionState>()
            .clipped_entities
            .len(),
        entities.len() / 2
    );
    for (i, entity) in entities.iter().copied().enumerate() {
        assert_eq!(
            world.get::<ProjectedSourceMaterial>(entity).unwrap().0,
            authored[i]
        );
        if i < entities.len() / 2 {
            assert!(
                world
                    .get::<MeshMaterial3d<StandardMaterial>>(entity)
                    .is_none()
            );
            let wrapped = wrapped_surface(world, entity);
            assert_eq!(wrapped.extension.clip.world_to_box, expected_plane);
            assert_ne!(wrapped.extension.surface.tint_enabled, 0);
        } else {
            assert!(
                world
                    .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
                    .is_none()
            );
            let handle = &world
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .unwrap()
                .0;
            assert_eq!(
                world
                    .resource::<Assets<StandardMaterial>>()
                    .get(handle)
                    .unwrap()
                    .base_color,
                expected_color
            );
        }
    }
}

#[test]
fn rapid_resolved_hover_converges_through_clipping_scheduler() {
    use crate::viewport::stage::StageInfo;
    let (mut app, entities, anchors) = large_hover_fixture(1280);
    let initial_revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    for i in 0..12 {
        app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[1 + i % 4].clone());
        app.world_mut()
            .resource_mut::<InspectionTransparency>()
            .set(1, Some(0.2 + i as f32 * 0.02))
            .unwrap();
        app.update();
        assert_surface_work_budget(&app, false);
        assert_eq!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .pick_revision(),
            initial_revision
        );
    }
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[2].clone());
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.transform.translation = Vec3::X;
        section.revision += 1;
    }
    app.update();
    let expected = app
        .world()
        .resource::<SectionBoxState>()
        .transform
        .to_matrix()
        .inverse();
    assert!(entities.iter().all(|entity| {
        wrapped_surface(app.world(), *entity)
            .extension
            .clip
            .world_to_box
            == expected
    }));
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        initial_revision + 1
    );
    // Force repeated local and global requests after the geometry transaction,
    // then stabilize and observe convergence rather than inspecting queue logic.
    for i in 0..12 {
        app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[1 + i % 4].clone());
        app.update();
    }
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[2].clone());
    app.world_mut()
        .resource_mut::<InspectionTransparency>()
        .set(1, Some(0.65))
        .unwrap();
    for _ in 0..24 {
        app.update();
    }
    for (i, entity) in entities.iter().enumerate() {
        let material = wrapped_surface(app.world(), *entity);
        assert_eq!(
            material.extension.surface.tint_enabled,
            u32::from(i >= entities.len() / 2)
        );
        assert_eq!(material.extension.surface.opacity, 0.65);
    }
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty()
    );
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        initial_revision + 1
    );
    app.world_mut()
        .resource_mut::<SectionBoxState>()
        .targets
        .clear();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.update();
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .active_materials
            .is_empty()
    );
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pending
            .is_empty()
    );
}

#[test]
#[ignore = "large-scene CPU benchmark; run explicitly in the qualified local build"]
fn measure_large_hover_reconciliation_convergence() {
    use std::time::Instant;
    for count in [1_000usize, 10_000, 100_000] {
        let (mut app, entities, anchors) = large_hover_fixture(count);
        app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[1].clone());
        let started = Instant::now();
        let mut max_update = std::time::Duration::ZERO;
        let mut max_queue = 0;
        let mut max_retirement = 0;
        let mut frames = 0;
        let mut totals = [0usize; 15];
        let mut preparation = std::time::Duration::ZERO;
        let mut reconciliation = std::time::Duration::ZERO;
        let mut commit = std::time::Duration::ZERO;
        let mut retirement = std::time::Duration::ZERO;
        let uniform = app
            .world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial::default());
        app.insert_resource(crate::viewport::presentation::UniformRenderMaterial(
            uniform,
        ));
        let active_updates = 300;
        loop {
            if frames < active_updates {
                app.world_mut().resource_mut::<HoveredTarget>().anchor =
                    Some(anchors[1 + frames % 4].clone());
                app.world_mut()
                    .resource_mut::<DisplayToggles>()
                    .renderer
                    .render_mode = if frames % 2 == 0 {
                    RenderMode::UniformColor
                } else {
                    RenderMode::Shaded
                };
            } else if frames == active_updates {
                app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[1].clone());
                app.world_mut()
                    .resource_mut::<DisplayToggles>()
                    .renderer
                    .render_mode = RenderMode::Shaded;
            }
            let update = Instant::now();
            app.update();
            max_update = max_update.max(update.elapsed());
            frames += 1;
            assert_surface_work_budget(&app, false);
            let work = app.world().resource::<SectionClipDiagnostics>().work;
            let counts = [
                work.queue_insertions,
                work.queue_removals,
                work.ordinary_attempts,
                work.committed,
                work.skipped,
                work.rejected,
                work.selection_membership_examined,
                work.hover_nodes_examined,
                work.dependency_events,
                work.dependency_users_examined,
                work.variant_preparations,
                work.retirement_checks,
                work.shared_variant_writes,
                work.ordinary_variant_allocations,
                work.ordinary_variant_publications,
            ];
            for (total, count) in totals.iter_mut().zip(counts) {
                *total += count;
            }
            preparation += work.preparation_time;
            reconciliation += work.reconciliation_time;
            commit += work.commit_time;
            retirement += work.retirement_time;
            let state = app.world().resource::<SectionClipProjectionState>();
            max_queue = max_queue.max(state.pending.len());
            max_retirement = max_retirement.max(state.retirement_queue.len());
            if frames > active_updates
                && state.pending.is_empty()
                && work.refresh_examined == 0
                && entities.iter().enumerate().all(|(i, entity)| {
                    wrapped_surface(app.world(), *entity)
                        .extension
                        .surface
                        .tint_enabled
                        == u32::from(i < count / 2)
                })
            {
                break;
            }
            assert!(
                frames <= active_updates + count.div_ceil(256) * 4 + 16,
                "presentation failed to converge"
            );
        }
        eprintln!(
            "renderables={count} frames={frames} convergence_frames={} elapsed_ms={:.3} max_update_ms={:.3} max_pending={max_queue} max_retirement={max_retirement} queue_in={} queue_out={} attempts={} committed={} skipped={} rejected={} selection_examined={} hover_examined={} dependency_events={} dependency_users={} variant_preparations={} retirement_checks={} shared_wrapper_writes={} ordinary_allocations={} ordinary_publications={} preparation={preparation:?} reconcile={reconciliation:?} commit={commit:?} retirement={retirement:?}",
            frames - active_updates,
            started.elapsed().as_secs_f64() * 1000.0,
            max_update.as_secs_f64() * 1000.0,
            totals[0],
            totals[1],
            totals[2],
            totals[3],
            totals[4],
            totals[5],
            totals[6],
            totals[7],
            totals[8],
            totals[9],
            totals[10],
            totals[11],
            totals[12],
            totals[13],
            totals[14]
        );
    }
}

fn assert_surface_work_budget(app: &App, geometric: bool) {
    let work = app.world().resource::<SectionClipDiagnostics>().work;
    assert!(work.ordinary_attempts <= 256, "{work:?}");
    if !geometric {
        assert_eq!(work.geometric_attempts, 0, "{work:?}");
    }
    assert_eq!(
        work.ordinary_attempts + work.geometric_attempts,
        work.committed + work.rejected + work.skipped,
        "{work:?}"
    );
    assert!(work.audit_examined <= 256 && work.refresh_examined <= 256);
    assert!(work.retirement_checks <= 256);
}

#[test]
fn large_clipped_render_mode_transitions_are_bounded_and_geometry_is_atomic() {
    use crate::viewport::presentation::UniformRenderMaterial;
    let count = 10_000;
    let (mut app, entities, _) = large_hover_fixture(count);
    let uniform = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.72, 0.72, 0.72),
            ..default()
        });
    app.insert_resource(UniformRenderMaterial(uniform));
    let revision = app
        .world()
        .resource::<SectionClipProjectionState>()
        .pick_revision();
    let set_mode = |app: &mut App, mode| {
        app.world_mut()
            .resource_mut::<DisplayToggles>()
            .renderer
            .render_mode = mode;
    };
    set_mode(&mut app, RenderMode::UniformColor);
    app.update();
    assert_surface_work_budget(&app, false);
    let work = app.world().resource::<SectionClipDiagnostics>().work;
    assert!(work.ordinary_attempts > 0);
    let tinted = entities
        .iter()
        .filter(|entity| {
            wrapped_surface(app.world(), **entity)
                .extension
                .surface
                .tint_enabled
                != 0
        })
        .count();
    assert!(tinted > 0 && tinted <= 256);
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision
    );
    for _ in 0..(count.div_ceil(256) * 3 + 4) {
        app.update();
        assert_surface_work_budget(&app, false);
    }
    assert!(entities.iter().all(|entity| {
        wrapped_surface(app.world(), *entity)
            .extension
            .surface
            .tint_enabled
            != 0
    }));

    set_mode(&mut app, RenderMode::Shaded);
    app.update();
    assert_surface_work_budget(&app, false);
    assert!(
        entities
            .iter()
            .filter(|entity| wrapped_surface(app.world(), **entity)
                .extension
                .surface
                .tint_enabled
                == 0)
            .count()
            <= 256
    );
    for i in 0..12 {
        set_mode(
            &mut app,
            if i % 2 == 0 {
                RenderMode::UniformColor
            } else {
                RenderMode::Shaded
            },
        );
        app.update();
        assert_surface_work_budget(&app, false);
        assert_eq!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .pick_revision(),
            revision
        );
    }
    set_mode(&mut app, RenderMode::UniformColor);
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.transform.translation = Vec3::Y;
        section.revision += 1;
    }
    app.update();
    assert_surface_work_budget(&app, true);
    assert_eq!(
        app.world()
            .resource::<SectionClipDiagnostics>()
            .work
            .geometric_attempts,
        count
    );
    let plane = app
        .world()
        .resource::<SectionBoxState>()
        .transform
        .to_matrix()
        .inverse();
    assert!(entities.iter().all(|entity| {
        let clip = &wrapped_surface(app.world(), *entity).extension.clip;
        clip.enabled != 0 && clip.world_to_box == plane
    }));
    assert_eq!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .pick_revision(),
        revision + 1
    );
    set_mode(&mut app, RenderMode::Shaded);
    for _ in 0..(count.div_ceil(256) * 3 + 4) {
        app.update();
        assert_surface_work_budget(&app, false);
    }
    assert!(entities.iter().all(|entity| {
        let surface = wrapped_surface(app.world(), *entity);
        surface.extension.surface.tint_enabled == 0 && surface.extension.clip.world_to_box == plane
    }));
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.pending.is_empty());
    assert_eq!(projection.clipped_entities.len(), count);
    assert_eq!(projection.pick_revision(), revision + 1);
}

#[derive(Component)]
struct CompetingSurfaceRoute;

fn prepare_binding_for_commit_test(
    world: &mut World,
    entity: Entity,
    source: Handle<StandardMaterial>,
) -> (
    super::transition::SurfaceBindingTransition,
    SurfaceVariantKey,
    Handle<SectionClipMaterial>,
    super::transition::SurfaceFrameSnapshot,
) {
    use super::support::{ComposedClipRoute, plan_surface_variant, surface_variant_key};
    use super::transition::{
        SurfaceBindingSnapshot, SurfaceBindingTransition, SurfaceFrameSnapshot,
    };
    let before = SurfaceBindingSnapshot::capture(&world.get_entity(entity).unwrap());
    let frame = SurfaceFrameSnapshot::capture(world);
    let composed = ComposedClipRoute::from_current(source.clone());
    let uniform = SectionClipUniform {
        world_to_box: Mat4::IDENTITY,
        enabled: 1,
        _padding: Vec3::ZERO,
    };
    let key = surface_variant_key(&composed, uniform, None);
    let plan = world.resource_scope(|world, mut projection: Mut<SectionClipProjectionState>| {
        world.resource_scope(|world, mut clips: Mut<Assets<SectionClipMaterial>>| {
            let originals = world.resource::<Assets<StandardMaterial>>();
            plan_surface_variant(
                key,
                originals.get(&source).unwrap(),
                None,
                originals.get(&source).map(|material| material.base_color),
                None,
                &mut clips,
                &mut projection.material_cache,
                uniform,
                None,
            )
            .unwrap()
        })
    });
    let handle = plan.handle.clone();
    (
        SurfaceBindingTransition::bind(entity, before, plan, composed),
        key,
        handle,
        frame,
    )
}

fn assert_committed_ownership(world: &World) {
    use usd_bevy::route::material::MaterialBindingOverride;
    let projection = world.resource::<SectionClipProjectionState>();
    let mut counted = HashMap::new();
    for (&entity, &key) in &projection.active_materials {
        let entity_ref = world
            .get_entity(entity)
            .expect("active logical user must exist");
        let claim = entity_ref
            .get::<MaterialBindingOverride>()
            .expect("active user must own binding");
        assert!(
            claim.belongs_to::<MeshMaterial3d<SectionClipMaterial>>()
                && claim.is_active_on(&entity_ref)
        );
        assert!(
            entity_ref
                .get::<MeshMaterial3d<StandardMaterial>>()
                .is_none()
        );
        assert_eq!(
            &entity_ref
                .get::<MeshMaterial3d<SectionClipMaterial>>()
                .unwrap()
                .0,
            projection.material_cache.get(&key).unwrap()
        );
        assert_eq!(projection.clipped_entities.contains(&entity), key.clipped);
        *counted.entry(key).or_insert(0) += 1;
    }
    assert_eq!(counted, projection.active_variant_users);
    assert_eq!(
        projection.active_entities.len(),
        projection.active_materials.len()
    );
}

#[test]
fn prepared_binding_commit_rejects_foreign_owner_despawn_and_stale_generation() {
    use crate::viewport::stage::StageInfo;
    use bevy::ecs::world::CommandQueue;
    use usd_bevy::route::material::MaterialBindingOverride;
    let mut app = clipping_test_app();
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..default()
    });
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let spawn = |world: &mut World| {
        world
            .spawn((
                Mesh3d(Handle::default()),
                MeshMaterial3d(source.clone()),
                ProjectedSourceMaterial(source.clone()),
            ))
            .id()
    };
    let first = spawn(world);
    let foreign = spawn(world);
    let removed = spawn(world);
    let stale = spawn(world);
    let (accepted, key, held, accepted_frame) =
        prepare_binding_for_commit_test(world, first, source.clone());
    let (blocked, _, _, blocked_frame) =
        prepare_binding_for_commit_test(world, foreign, source.clone());
    let (despawned, _, _, despawned_frame) =
        prepare_binding_for_commit_test(world, removed, source.clone());
    let (old_stage, _, _, old_stage_frame) =
        prepare_binding_for_commit_test(world, stale, source.clone());
    let mut queue = CommandQueue::default();
    queue.push(move |world: &mut World| {
        accepted.commit(world, &accepted_frame);
    });
    queue.push(move |world: &mut World| {
        world.entity_mut(foreign).insert((
            CompetingSurfaceRoute,
            MaterialBindingOverride::for_component::<CompetingSurfaceRoute>(),
        ));
    });
    queue.push(move |world: &mut World| {
        blocked.commit(world, &blocked_frame);
    });
    queue.push(move |world: &mut World| {
        world.despawn(removed);
    });
    queue.push(move |world: &mut World| {
        despawned.commit(world, &despawned_frame);
    });
    queue.push(|world: &mut World| {
        world.resource_mut::<StageInfo>().activation_generation = 2;
    });
    queue.push(move |world: &mut World| {
        old_stage.commit(world, &old_stage_frame);
    });
    queue.apply(world);
    assert_committed_ownership(world);
    let projection = world.resource::<SectionClipProjectionState>();
    assert_eq!(projection.active_materials.len(), 1);
    assert_eq!(projection.active_variant_users.get(&key), Some(&1));
    assert!(world.get::<CompetingSurfaceRoute>(foreign).is_some());
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(foreign)
            .is_none()
    );
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(stale)
            .is_none()
    );
    assert!(
        world
            .resource::<Assets<SectionClipMaterial>>()
            .get(&held)
            .is_some()
    );
    assert_eq!(world.resource::<SectionClipDiagnostics>().work.rejected, 3);
}

#[test]
fn source_replacement_before_commit_cannot_overwrite_latest_material() {
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let first = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let latest = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.9, 0.2, 0.3),
            ..default()
        });
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(first.clone()),
            ProjectedSourceMaterial(first.clone()),
        ))
        .id();
    let (obsolete, old_key, held, obsolete_frame) =
        prepare_binding_for_commit_test(world, entity, first);
    world.entity_mut(entity).insert((
        ProjectedSourceMaterial(latest.clone()),
        MeshMaterial3d(latest.clone()),
    ));
    assert!(!obsolete.commit(world, &obsolete_frame));
    assert!(
        world
            .resource::<SectionClipProjectionState>()
            .active_materials
            .is_empty()
    );
    assert!(
        world
            .resource::<SectionClipProjectionState>()
            .retired_variants
            .contains(&old_key)
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        latest
    );
    assert!(
        world
            .resource::<Assets<SectionClipMaterial>>()
            .get(&held)
            .is_some()
    );
    let (current, _, _, current_frame) =
        prepare_binding_for_commit_test(world, entity, latest.clone());
    assert!(current.commit(world, &current_frame));
    assert_committed_ownership(world);
    assert_eq!(
        wrapped_surface(world, entity).base.base_color,
        Color::srgb(0.9, 0.2, 0.3)
    );
}

#[test]
fn foreign_claim_release_is_recovered_by_the_production_audit() {
    use usd_bevy::route::material::MaterialBindingOverride;
    let (mut app, _, entities) = inspected_missing_source_fixture(2);
    let entity = entities[0];
    let sibling = entities[1];
    let replacement = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.8, 0.4, 0.2),
            ..default()
        });
    for _ in 0..3 {
        app.world_mut().entity_mut(entity).insert((
            CompetingSurfaceRoute,
            MaterialBindingOverride::for_component::<CompetingSurfaceRoute>(),
        ));
        app.update();
        assert_committed_ownership(app.world());
        assert!(
            app.world()
                .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
                .is_none()
        );
        assert!(
            app.world()
                .get::<MeshMaterial3d<SectionClipMaterial>>(sibling)
                .is_some()
        );
        // Source changes while the foreign route owns the entity; then remove
        // only its concrete owner, leaving the inactive claim marker in place.
        app.world_mut()
            .entity_mut(entity)
            .insert(ProjectedSourceMaterial(replacement.clone()));
        app.update();
        app.world_mut()
            .entity_mut(entity)
            .remove::<CompetingSurfaceRoute>();
        for _ in 0..5 {
            app.update();
        }
        assert_committed_ownership(app.world());
        assert_eq!(
            wrapped_surface(app.world(), entity).base.base_color,
            Color::srgb(0.8, 0.4, 0.2)
        );
        assert!(
            !app.world()
                .resource::<SectionClipDiagnostics>()
                .foreign_owned_entities
                .contains(&entity)
        );
    }
}

#[test]
fn same_id_source_mutation_rejects_plan_without_editing_shared_variant() {
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let original_color = Color::srgb(0.8, 0.1, 0.2);
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: original_color,
            ..default()
        });
    let first = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let second = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (initial, key, shared, frame) =
        prepare_binding_for_commit_test(world, first, source.clone());
    assert!(initial.commit(world, &frame));
    assert_eq!(
        wrapped_surface(world, first).base.base_color,
        original_color
    );
    let middle = Color::srgb(0.1, 0.2, 0.8);
    world
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&source)
        .unwrap()
        .base_color = middle;
    let (obsolete, _, same_handle, frame) =
        prepare_binding_for_commit_test(world, second, source.clone());
    assert_eq!(same_handle, shared);
    // Preparation itself must not mutate the asset already used by first.
    assert_eq!(
        wrapped_surface(world, first).base.base_color,
        original_color
    );
    let latest = Color::srgb(0.2, 0.8, 0.1);
    world
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&source)
        .unwrap()
        .base_color = latest;
    assert!(!obsolete.commit(world, &frame));
    assert_eq!(
        wrapped_surface(world, first).base.base_color,
        original_color
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(second)
            .unwrap()
            .0,
        source
    );
    assert_eq!(
        world
            .resource::<SectionClipProjectionState>()
            .active_variant_users
            .get(&key),
        Some(&1)
    );
    let (current, _, _, frame) = prepare_binding_for_commit_test(world, second, source);
    assert!(current.commit(world, &frame));
    assert_committed_ownership(world);
    assert_eq!(wrapped_surface(world, first).base.base_color, latest);
    assert_eq!(wrapped_surface(world, second).base.base_color, latest);
    assert_eq!(
        world
            .resource::<SectionClipDiagnostics>()
            .work
            .shared_variant_writes,
        1
    );
}

#[test]
fn synchronous_wrapper_observer_invalidates_same_id_preparation() {
    use bevy::ecs::lifecycle::Insert;
    use bevy::ecs::observer::On;
    let mut app = clipping_test_app();
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let authored = source.clone();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut assets: ResMut<Assets<StandardMaterial>>| {
            if event.entity == entity {
                assets.get_mut(&authored).unwrap().metallic = 0.75;
            }
        },
    );
    let world = app.world_mut();
    let (obsolete, _, held, frame) = prepare_binding_for_commit_test(world, entity, source.clone());
    assert!(!obsolete.commit(world, &frame));
    assert!(
        world
            .resource::<SectionClipProjectionState>()
            .active_materials
            .is_empty()
    );
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
    assert_eq!(
        world
            .resource::<Assets<StandardMaterial>>()
            .get(&source)
            .unwrap()
            .metallic,
        0.75
    );
    assert_eq!(
        world
            .resource::<Assets<SectionClipMaterial>>()
            .get(&held)
            .unwrap()
            .base
            .metallic,
        0.0
    );
    assert_committed_ownership(world);
}

#[test]
fn presentation_policy_change_between_preparation_and_commit_is_rejected() {
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (obsolete, _, _, frame) = prepare_binding_for_commit_test(world, entity, source.clone());
    world.resource_mut::<DisplayToggles>().renderer.render_mode = RenderMode::UniformColor;
    assert!(!obsolete.commit(world, &frame));
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
    assert_committed_ownership(world);
}

#[test]
fn material_event_burst_coalesces_without_unbounded_ingestion() {
    use bevy::ecs::message::Messages;
    let mut app = clipping_test_app();
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    app.update();
    {
        let mut events = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<StandardMaterial>>>();
        for _ in 0..10_000 {
            events.write(AssetEvent::Modified { id: source.id() });
        }
    }
    app.update();
    let work = app.world().resource::<SectionClipDiagnostics>().work;
    assert!(work.dependency_events >= 10_000);
    assert_eq!(work.coalesced_dependency_batches, 1);
    assert_eq!(work.dependency_events_examined, 0);
    assert!(work.ordinary_attempts <= 256);
}

#[test]
fn deep_hover_ancestry_resumes_with_a_shared_step_budget() {
    use super::work::advance_hover_ancestry;
    use bevy::ecs::system::SystemState;
    let mut world = World::new();
    let root = world.spawn_empty().id();
    let mut leaf = root;
    for _ in 0..300 {
        leaf = world.spawn(ChildOf(leaf)).id();
    }
    let mut system = SystemState::<Query<&ChildOf>>::new(&mut world);
    let parents = system.get(&world).unwrap();
    let mut cursors = HashMap::new();
    let mut total = 0;
    for _ in 0..30 {
        let mut remaining = 16;
        let answer =
            advance_hover_ancestry(leaf, Some(root), 1, &parents, &mut cursors, &mut remaining);
        assert!(remaining <= 16);
        total += 16 - remaining;
        if answer == Some(true) {
            assert_eq!(total, 300);
            assert!(cursors.is_empty());
            return;
        }
        assert!(answer.is_none());
        assert!(cursors.contains_key(&leaf));
    }
    panic!("stable hover ancestry must converge");
}

fn prepare_release_for_commit_test(
    world: &World,
    entity: Entity,
    route: super::support::ComposedClipRoute,
) -> (
    super::transition::SurfaceBindingTransition,
    super::transition::SurfaceFrameSnapshot,
) {
    use super::transition::{
        SurfaceBindingSnapshot, SurfaceBindingTransition, SurfaceFrameSnapshot,
    };
    let before = SurfaceBindingSnapshot::capture(&world.get_entity(entity).unwrap());
    let frame = SurfaceFrameSnapshot::capture(world);
    let transition = SurfaceBindingTransition::release(
        entity,
        before,
        Some(route),
        world.resource::<Assets<StandardMaterial>>(),
    );
    (transition, frame)
}

#[test]
fn release_rejects_same_id_mutation_before_commit_and_retries() {
    use super::support::ComposedClipRoute;
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (bind, _, _, frame) = prepare_binding_for_commit_test(world, entity, source.clone());
    assert!(bind.commit(world, &frame));
    let (release, frame) = prepare_release_for_commit_test(
        world,
        entity,
        ComposedClipRoute::from_current(source.clone()),
    );
    world
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&source)
        .unwrap()
        .metallic = 0.6;
    assert!(!release.commit(world, &frame));
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_some()
    );
    assert_committed_ownership(world);
    let (release, frame) = prepare_release_for_commit_test(
        world,
        entity,
        ComposedClipRoute::from_current(source.clone()),
    );
    assert!(release.commit(world, &frame));
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
    assert!(
        world
            .resource::<SectionClipProjectionState>()
            .active_materials
            .is_empty()
    );
    assert_committed_ownership(world);
}

#[test]
fn release_observer_rejection_preserves_shared_ordinary_and_clipped_assets() {
    use super::support::ComposedClipRoute;
    use bevy::ecs::lifecycle::Remove;
    use bevy::ecs::observer::On;
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            alpha_mode: AlphaMode::Mask(0.35),
            ..default()
        });
    let tint = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.2, 0.4, 0.6),
            ..default()
        });
    let old = world.resource_scope(|world, mut projection: Mut<SectionClipProjectionState>| {
        projection.ordinary_variants.resolve(
            &mut world.resource_mut::<Assets<StandardMaterial>>(),
            &source,
            &tint,
        )
    });
    let unrelated = world
        .spawn((Mesh3d(Handle::default()), MeshMaterial3d(old.clone())))
        .id();
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let sibling = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    for id in [entity, sibling] {
        let (bind, _, _, frame) = prepare_binding_for_commit_test(world, id, source.clone());
        assert!(bind.commit(world, &frame));
    }
    world
        .resource_mut::<Assets<StandardMaterial>>()
        .get_mut(&source)
        .unwrap()
        .alpha_mode = AlphaMode::Mask(0.7);
    let authored = source.clone();
    app.add_observer(
        move |event: On<Remove<MeshMaterial3d<SectionClipMaterial>>>,
              mut assets: ResMut<Assets<StandardMaterial>>| {
            if event.entity == entity {
                let mut material = assets.get_mut(&authored).unwrap();
                if material.metallic == 0.0 {
                    material.metallic = 0.75;
                }
            }
        },
    );
    let world = app.world_mut();
    let route = || ComposedClipRoute {
        route: tint.clone(),
        original: Some(source.clone()),
        selection_base: None,
        selection_override: false,
    };
    let (release, frame) = prepare_release_for_commit_test(world, entity, route());
    assert!(!release.commit(world, &frame));
    assert_eq!(
        world
            .resource::<Assets<StandardMaterial>>()
            .get(&old)
            .unwrap()
            .alpha_mode,
        AlphaMode::Mask(0.35)
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(unrelated)
            .unwrap()
            .0,
        old
    );
    assert_eq!(
        wrapped_surface(world, sibling).base.alpha_mode,
        AlphaMode::Mask(0.35)
    );
    assert_eq!(
        wrapped_surface(world, entity).base.alpha_mode,
        AlphaMode::Mask(0.35)
    );
    assert_eq!(
        world
            .resource::<SectionClipDiagnostics>()
            .work
            .ordinary_variant_publications,
        0
    );
    assert_committed_ownership(world);
    let (release, frame) = prepare_release_for_commit_test(world, entity, route());
    assert!(release.commit(world, &frame));
    let current = &world
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0;
    assert_ne!(current, &old);
    assert_eq!(
        world
            .resource::<Assets<StandardMaterial>>()
            .get(current)
            .unwrap()
            .alpha_mode,
        AlphaMode::Mask(0.7)
    );
    assert_eq!(
        world
            .resource::<Assets<StandardMaterial>>()
            .get(&old)
            .unwrap()
            .alpha_mode,
        AlphaMode::Mask(0.35)
    );
    assert_committed_ownership(world);
}

#[test]
fn release_observer_installed_new_binding_is_not_overwritten() {
    use super::support::ComposedClipRoute;
    use bevy::ecs::lifecycle::Remove;
    use bevy::ecs::observer::On;
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let newer = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.7, 0.3, 0.1),
            ..default()
        });
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (bind, _, _, frame) = prepare_binding_for_commit_test(world, entity, source.clone());
    assert!(bind.commit(world, &frame));
    let replacement = newer.clone();
    app.add_observer(
        move |event: On<Remove<MeshMaterial3d<SectionClipMaterial>>>, mut commands: Commands| {
            if event.entity == entity {
                commands.entity(entity).insert((
                    MeshMaterial3d(replacement.clone()),
                    ProjectedSourceMaterial(replacement.clone()),
                ));
            }
        },
    );
    let world = app.world_mut();
    let (release, frame) =
        prepare_release_for_commit_test(world, entity, ComposedClipRoute::from_current(source));
    release.commit(world, &frame);
    world.flush();
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        newer
    );
    assert_eq!(
        world.get::<ProjectedSourceMaterial>(entity).unwrap().0,
        newer
    );
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert_committed_ownership(world);
}

#[test]
fn release_observer_stage_change_does_not_restore_retired_wrapper() {
    use super::support::ComposedClipRoute;
    use crate::viewport::stage::StageInfo;
    use bevy::ecs::lifecycle::Remove;
    use bevy::ecs::observer::On;
    let mut app = clipping_test_app();
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..default()
    });
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (bind, _, _, frame) = prepare_binding_for_commit_test(world, entity, source.clone());
    assert!(bind.commit(world, &frame));
    app.add_observer(
        move |event: On<Remove<MeshMaterial3d<SectionClipMaterial>>>,
              mut stage: ResMut<StageInfo>| {
            if event.entity == entity {
                stage.activation_generation = 2;
            }
        },
    );
    let world = app.world_mut();
    let (release, frame) =
        prepare_release_for_commit_test(world, entity, ComposedClipRoute::from_current(source));
    release.commit(world, &frame);
    assert_eq!(world.resource::<StageInfo>().activation_generation, 2);
    assert!(
        world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert!(
        world
            .resource::<SectionClipProjectionState>()
            .active_materials
            .is_empty()
    );
    assert_committed_ownership(world);
}

#[test]
fn shared_clipped_asset_edit_after_preparation_is_not_overwritten() {
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let first = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let second = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (bind, _, shared, frame) = prepare_binding_for_commit_test(world, first, source.clone());
    assert!(bind.commit(world, &frame));
    let (bind, _, _, frame) = prepare_binding_for_commit_test(world, second, source.clone());
    world
        .resource_mut::<Assets<SectionClipMaterial>>()
        .get_mut(&shared)
        .unwrap()
        .base
        .metallic = 0.43;
    assert!(!bind.commit(world, &frame));
    assert_eq!(wrapped_surface(world, first).base.metallic, 0.43);
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(second)
            .unwrap()
            .0,
        source
    );
    assert_committed_ownership(world);
}

#[test]
fn idle_overlay_retirement_retries_until_external_handle_is_released() {
    use super::support::ComposedClipRoute;
    let mut app = clipping_test_app();
    let world = app.world_mut();
    let source = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = world
        .spawn((
            Mesh3d(Handle::default()),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
        ))
        .id();
    let (bind, key, held, frame) = prepare_binding_for_commit_test(world, entity, source.clone());
    assert!(bind.commit(world, &frame));
    let (release, frame) =
        prepare_release_for_commit_test(world, entity, ComposedClipRoute::from_current(source));
    assert!(release.commit(world, &frame));
    world.resource_mut::<SectionBoxState>().enabled = false;
    let id = held.id();
    for _ in 0..5 {
        app.update();
        assert!(
            app.world()
                .resource::<Assets<SectionClipMaterial>>()
                .get(id)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .retired_variants
                .contains(&key)
        );
    }
    drop(held);
    for _ in 0..5 {
        app.update();
    }
    assert!(
        app.world()
            .resource::<Assets<SectionClipMaterial>>()
            .get(id)
            .is_none()
    );
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .retired_variants
            .contains(&key)
    );
}
