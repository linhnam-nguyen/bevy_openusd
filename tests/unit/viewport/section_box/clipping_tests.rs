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
        .init_asset::<Mesh>()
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
fn section_and_crop_use_intersection_not_union() {
    let extension = SectionClipExtension {
        clip: SectionClipUniform {
            world_to_box: Mat4::from_scale(Vec3::splat(0.5)),
            enabled: 1,
            world_to_crop: Mat4::from_translation(Vec3::new(-1.0, 0.0, 0.0)),
            crop_enabled: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(extension.keeps_world_point(Vec3::new(0.75, 0.0, 0.0)));
    assert!(!extension.keeps_world_point(Vec3::ZERO));
    assert!(!extension.keeps_world_point(Vec3::new(1.25, 0.0, 0.0)));
    let mut uncropped = extension;
    uncropped.clip.crop_enabled = 0;
    assert!(uncropped.keeps_world_point(Vec3::ZERO));
    assert!(!uncropped.keeps_world_point(Vec3::new(1.25, 0.0, 0.0)));
}

#[test]
fn crop_only_route_enters_accepted_geometry_and_uncrop_releases_it() {
    use crate::viewport::navigation::section_box::crop::ViewportCrop;
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::PrimitiveTopology;
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    use viewport_protocol::viewport::interaction::CropBoxPose;

    let mut app = clipping_test_app();
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = false;
        section.visible = false;
    }
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.0; 3],
            half_extents: [0.5; 3],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.insert_resource(crop);
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh),
            GlobalTransform::IDENTITY,
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            UsdPrimRef {
                path: "/World/CropOnly".to_owned(),
            },
        ))
        .id();
    for _ in 0..4 {
        app.update();
    }
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.clipped_entities.contains(&entity));
    let key = projection
        .active_materials
        .get(&entity)
        .expect("accepted crop route");
    assert!(key.cropped && !key.clipped);
    assert_committed_ownership(app.world());
    app.world_mut().resource_mut::<ViewportCrop>().clear();
    for _ in 0..4 {
        app.update();
    }
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .clipped_entities
            .contains(&entity)
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
}

#[test]
fn rejected_crop_binding_masks_until_current_source_recovers() {
    use crate::viewport::navigation::section_box::crop::ViewportCrop;
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::PrimitiveTopology;
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    use viewport_protocol::viewport::interaction::CropBoxPose;

    let mut app = clipping_test_app();
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = false;
        section.visible = false;
    }
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.0; 3],
            half_extents: [0.5; 3],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.insert_resource(crop);
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh),
            GlobalTransform::IDENTITY,
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            UsdPrimRef {
                path: "/World/CropOnly".to_owned(),
            },
        ))
        .id();
    app.add_observer(
        |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
         sources: Query<&ProjectedSourceMaterial>,
         mut materials: ResMut<Assets<StandardMaterial>>,
         mut fired: Local<bool>| {
            if !*fired
                && let Ok(source) = sources.get(event.entity)
                && let Some(mut material) = materials.get_mut(&source.0)
            {
                *fired = true;
                material.base_color = Color::srgb(0.9, 0.1, 0.2);
            }
        },
    );
    let original = bevy::camera::visibility::RenderLayers::layer(3);
    app.world_mut().entity_mut(entity).insert(original.clone());
    app.update();
    {
        let projection = app.world().resource::<SectionClipProjectionState>();
        assert!(projection.geometry_pending.contains(&entity));
        assert!(projection.is_excluded(entity));
        assert!(!projection.clipped_entities.contains(&entity));
        assert!(!projection.keeps_occurrence_point(entity, Vec3::ZERO));
        assert_eq!(
            app.world()
                .get::<bevy::camera::visibility::RenderLayers>(entity),
            Some(&bevy::camera::visibility::RenderLayers::none())
        );
    }
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(
        app.world()
            .get::<bevy::camera::visibility::RenderLayers>(entity),
        Some(&original)
    );
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(projection.clipped_entities.contains(&entity));
    let key = projection
        .active_materials
        .get(&entity)
        .expect("accepted crop route");
    assert!(key.cropped && !key.clipped);
    assert_committed_ownership(app.world());
    app.world_mut().resource_mut::<ViewportCrop>().clear();
    for _ in 0..4 {
        app.update();
    }
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .clipped_entities
            .contains(&entity)
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
}

// Use the production clipping system and observers, not a second transaction.
fn material_fence_fixture() -> (App, Handle<Mesh>) {
    use crate::viewport::navigation::section_box::crop::ViewportCrop;
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::PrimitiveTopology;
    use viewport_protocol::viewport::interaction::CropBoxPose;

    let mut app = clipping_test_app();
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = false;
        section.visible = false;
    }
    let mut crop = ViewportCrop::default();
    crop.restore(
        1,
        CropBoxPose {
            center: [0.0; 3],
            half_extents: [0.5; 3],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        },
    )
    .expect("valid crop");
    app.insert_resource(crop);
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    (app, mesh)
}

fn material_fence_source(app: &mut App) -> Handle<StandardMaterial> {
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default())
}

fn material_fence_occurrence(
    app: &mut App,
    mesh: &Handle<Mesh>,
    material: &Handle<StandardMaterial>,
    path: &str,
) -> Entity {
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    app.world_mut()
        .spawn((
            Mesh3d(mesh.clone()),
            GlobalTransform::IDENTITY,
            MeshMaterial3d(material.clone()),
            ProjectedSourceMaterial(material.clone()),
            UsdPrimRef {
                path: path.to_owned(),
            },
        ))
        .id()
}

fn assert_material_fence_accepted(world: &World, entity: Entity) {
    let projection = world.resource::<SectionClipProjectionState>();
    assert!(
        projection.clipped_entities.contains(&entity),
        "{entity:?} not accepted"
    );
    assert!(!projection.geometry_pending.contains(&entity));
    let key = projection.active_materials[&entity];
    let handle = &world
        .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
        .unwrap()
        .0;
    let clip = world
        .resource::<Assets<SectionClipMaterial>>()
        .get(handle)
        .unwrap();
    assert!(super::material_fence::accepted_variant_current(
        projection,
        key,
        world.resource::<Assets<StandardMaterial>>(),
        clip,
    ));
}

fn assert_material_fence_withdrawn(world: &World, entity: Entity) {
    use bevy::camera::visibility::RenderLayers;
    let projection = world.resource::<SectionClipProjectionState>();
    assert!(
        projection.geometry_pending.contains(&entity),
        "{entity:?} not pending"
    );
    assert!(projection.is_excluded(entity));
    assert!(!projection.clipped_entities.contains(&entity));
    assert!(!projection.keeps_occurrence_point(entity, Vec3::ZERO));
    assert_eq!(
        world.get::<RenderLayers>(entity),
        Some(&RenderLayers::none())
    );
}

#[test]
fn late_ordinary_route_rejects_the_other_valid_tint() {
    run_ordinary_route_mutation(OrdinaryRouteMutation::SelectionAsHover);
    run_ordinary_route_mutation(OrdinaryRouteMutation::HoverAsSelection);
}

#[test]
fn late_ordinary_route_rejects_corrupted_uniform_base_content() {
    run_ordinary_route_mutation(OrdinaryRouteMutation::UniformAssetAsAuthored);
}

#[test]
fn late_ordinary_route_rejects_an_authored_binding_for_a_uniform_base() {
    run_ordinary_route_mutation(OrdinaryRouteMutation::UniformBindingAsAuthored);
}

#[derive(Clone, Copy)]
enum OrdinaryRouteMutation {
    SelectionAsHover,
    HoverAsSelection,
    UniformAssetAsAuthored,
    UniformBindingAsAuthored,
}

fn run_ordinary_route_mutation(mutation: OrdinaryRouteMutation) {
    use crate::viewport::navigation::selection::{
        HoverColorMaterial, SelectedRenderableProjection, SelectedTargets, SelectionBaseMaterial,
        SelectionColorMaterial, SelectionColorOverride, SelectionColorOverrideState,
        register_selection_projection_observers, sync_selected_renderable_projection,
        sync_selection_color_overrides,
    };
    use crate::viewport::presentation::UniformRenderMaterial;
    use crate::viewport::presentation::material::{
        SurfaceVariants, matches_ordinary_variant, same_material_content,
    };
    use bevy::camera::visibility::RenderLayers;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    use viewport_protocol::{ColorRgb8, RenderMode, SceneAnchor, SelectionReadModel};

    let selected = !matches!(mutation, OrdinaryRouteMutation::HoverAsSelection);
    let base_asset = matches!(mutation, OrdinaryRouteMutation::UniformAssetAsAuthored);
    let base_binding = matches!(mutation, OrdinaryRouteMutation::UniformBindingAsAuthored);
    let wrong_base = base_asset || base_binding;
    let (mut app, mesh) = material_fence_fixture();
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
    let (source, selection, hover, uniform) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.add(StandardMaterial {
                double_sided: true,
                cull_mode: None,
                ..default()
            }),
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial {
                base_color: Color::srgb(0.35, 0.35, 0.35),
                ..default()
            }),
        )
    };
    app.insert_resource(SelectionColorMaterial(selection.clone()))
        .insert_resource(HoverColorMaterial(hover.clone()))
        .insert_resource(UniformRenderMaterial(uniform.clone()));
    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.selection.color_change_enabled = true;
        settings.0.selection.hover_color_change_enabled = true;
        settings.0.selection.selection_color = ColorRgb8::new(0x10, 0x80, 0xF0);
        settings.0.selection.hover_color = ColorRgb8::new(0xF0, 0x80, 0x10);
    }
    if wrong_base {
        app.world_mut()
            .resource_mut::<DisplayToggles>()
            .renderer
            .render_mode = RenderMode::UniformColor;
    }
    let a_source = material_fence_source(&mut app);
    let c_source = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &a_source, "/World/Trigger");
    let b = material_fence_occurrence(&mut app, &mesh, &source, "/World/Ordinary");
    let c = material_fence_occurrence(&mut app, &mesh, &c_source, "/World/Unrelated");
    let inside = Transform::from_scale(Vec3::splat(0.1));
    let original = RenderLayers::layer(3);
    app.world_mut()
        .entity_mut(b)
        .insert((inside, GlobalTransform::from(inside), original.clone()));
    let independent_source = material_fence_source(&mut app);
    let independent =
        material_fence_occurrence(&mut app, &mesh, &independent_source, "/World/Independent");
    let independent_binding = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.2, 0.9, 0.3),
            ..default()
        });
    app.world_mut().entity_mut(independent).insert((
        inside,
        GlobalTransform::from(inside),
        MeshMaterial3d(independent_binding.clone()),
    ));
    let anchor = SceneAnchor::active_session("/World/Ordinary");
    app.insert_resource(SceneAnchorIndex::from_test_entity(anchor.clone(), b));
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchor.clone());
    if selected {
        app.world_mut()
            .resource_mut::<SelectedTargets>()
            .replace(SelectionReadModel {
                primary: Some(anchor.clone()),
                targets: vec![anchor.clone()],
            })
            .expect("valid selection");
    }
    for _ in 0..8 {
        app.update();
    }
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(b)
            .is_none()
    );
    assert_eq!(app.world().get::<RenderLayers>(b), Some(&original));
    assert_material_fence_accepted(app.world(), c);
    assert!(super::material_fence::ordinary_route_current(
        app.world(),
        b
    ));
    let expected_template = if selected { &selection } else { &hover };
    assert_eq!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .accepted_tint_template(b, app.world()),
        Some(expected_template),
    );
    let binding = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(b)
        .unwrap()
        .0
        .clone();
    let base = app
        .world()
        .get::<SelectionBaseMaterial>(b)
        .unwrap()
        .0
        .clone();
    let (authored_before, uniform_before, base_before, tint_before) = {
        let assets = app.world().resource::<Assets<StandardMaterial>>();
        if wrong_base {
            assert_ne!(base, source);
            assert_ne!(base, uniform);
            assert!(matches_ordinary_variant(assets, &source, &uniform, &base));
            assert!(!same_material_content(
                assets.get(&source).unwrap(),
                assets.get(&base).unwrap(),
            ));
        }
        (
            assets.get(&source).unwrap().clone(),
            assets.get(&uniform).unwrap().clone(),
            assets.get(&base).unwrap().clone(),
            assets.get(&binding).unwrap().clone(),
        )
    };
    if base_binding {
        // Binding-only invalidation: this observer cannot write any asset.
        let authored_base = source.clone();
        app.add_observer(
            move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
                  mut bases: Query<&mut SelectionBaseMaterial>,
                  mut fired: Local<bool>| {
                if event.entity == a && !*fired {
                    *fired = true;
                    bases.get_mut(b).unwrap().0 = authored_base.clone();
                }
            },
        );
    } else {
        let changed = if base_asset {
            base.clone()
        } else {
            binding.clone()
        };
        let alternative = {
            let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
            let alternative_handle = if base_asset {
                source.clone()
            } else {
                let template = if selected { &hover } else { &selection };
                SurfaceVariants::default().resolve(&mut assets, &source, template)
            };
            assert_ne!(changed, alternative_handle);
            let alternative = assets.get(&alternative_handle).unwrap().clone();
            assert!(!same_material_content(
                assets.get(&changed).unwrap(),
                &alternative
            ));
            alternative
        };
        // Asset-only invalidation: no query or command can edit B's bindings.
        app.add_observer(
            move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
                  mut assets: ResMut<Assets<StandardMaterial>>,
                  mut fired: Local<bool>| {
                if event.entity == a && !*fired {
                    *fired = true;
                    *assets.get_mut(&changed).unwrap() = alternative.clone();
                }
            },
        );
    }
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    // Check the same update, before either ordinary owner can repair B.
    assert_material_fence_withdrawn(app.world(), b);
    assert!(!super::material_fence::ordinary_route_current(
        app.world(),
        b
    ));
    assert_material_fence_accepted(app.world(), c);
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(b)
            .unwrap()
            .0,
        binding
    );
    let expected_base = if base_binding { &source } else { &base };
    assert_eq!(
        &app.world().get::<SelectionBaseMaterial>(b).unwrap().0,
        expected_base
    );
    assert!(app.world().get::<SelectionColorOverride>(b).is_some());
    assert_eq!(
        app.world().get::<ProjectedSourceMaterial>(b).unwrap().0,
        source
    );
    assert_eq!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .accepted_tint_template(b, app.world()),
        Some(expected_template),
    );
    {
        let assets = app.world().resource::<Assets<StandardMaterial>>();
        assert!(same_material_content(
            assets.get(&source).unwrap(),
            &authored_before
        ));
        assert!(same_material_content(
            assets.get(&uniform).unwrap(),
            &uniform_before
        ));
        if base_asset {
            assert!(same_material_content(
                assets.get(&base).unwrap(),
                &authored_before
            ));
            assert!(same_material_content(
                assets.get(&binding).unwrap(),
                &tint_before
            ));
        } else if base_binding {
            assert!(same_material_content(
                assets.get(&base).unwrap(),
                &base_before
            ));
            assert!(same_material_content(
                assets.get(&binding).unwrap(),
                &tint_before
            ));
        }
    }
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .is_excluded(independent)
    );
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(independent)
            .unwrap()
            .0,
        independent_binding
    );
    for _ in 0..8 {
        app.update();
    }
    assert!(super::material_fence::ordinary_route_current(
        app.world(),
        b
    ));
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .is_excluded(b)
    );
    assert_eq!(app.world().get::<RenderLayers>(b), Some(&original));
    if wrong_base {
        let recovered = &app.world().get::<SelectionBaseMaterial>(b).unwrap().0;
        assert!(matches_ordinary_variant(
            app.world().resource::<Assets<StandardMaterial>>(),
            &source,
            &uniform,
            recovered,
        ));
        assert_material_fence_accepted(app.world(), c);
        // A real render-mode transition changes the exact base policy.
        for mode in [RenderMode::Shaded, RenderMode::UniformColor] {
            app.world_mut()
                .resource_mut::<DisplayToggles>()
                .renderer
                .render_mode = mode;
            for _ in 0..8 {
                app.update();
            }
            let recovered = &app.world().get::<SelectionBaseMaterial>(b).unwrap().0;
            if mode == RenderMode::Shaded {
                assert_eq!(recovered, &source);
            } else {
                assert!(matches_ordinary_variant(
                    app.world().resource::<Assets<StandardMaterial>>(),
                    &source,
                    &uniform,
                    recovered,
                ));
            }
            assert!(super::material_fence::ordinary_route_current(
                app.world(),
                b
            ));
            assert_eq!(app.world().get::<RenderLayers>(b), Some(&original));
        }
    }
    // A real tint-policy transition, unlike asset corruption, must be accepted.
    if selected {
        app.world_mut()
            .resource_mut::<SelectedTargets>()
            .clear()
            .unwrap();
    } else {
        app.world_mut()
            .resource_mut::<SelectedTargets>()
            .replace(SelectionReadModel {
                primary: Some(anchor.clone()),
                targets: vec![anchor],
            })
            .unwrap();
    }
    for _ in 0..8 {
        app.update();
    }
    let next_template = if selected { &hover } else { &selection };
    assert_eq!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .accepted_tint_template(b, app.world()),
        Some(next_template),
    );
    assert!(super::material_fence::ordinary_route_current(
        app.world(),
        b
    ));
    assert_eq!(app.world().get::<RenderLayers>(b), Some(&original));
}

#[test]
fn late_generated_clip_asset_mutation_withdraws_its_users() {
    use usd_bevy::route::material::ProjectedSourceMaterial;

    let (mut app, mesh) = material_fence_fixture();
    let a_source = material_fence_source(&mut app);
    let b_source = material_fence_source(&mut app);
    let c_source = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &a_source, "/World/Trigger");
    let b = material_fence_occurrence(&mut app, &mesh, &b_source, "/World/SharedB");
    let c = material_fence_occurrence(&mut app, &mesh, &b_source, "/World/SharedC");
    let unrelated = material_fence_occurrence(&mut app, &mesh, &c_source, "/World/Other");
    for _ in 0..8 {
        app.update();
    }
    let changed = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(b)
        .unwrap()
        .0
        .clone();
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(c)
            .unwrap()
            .0,
        changed
    );
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut assets: ResMut<Assets<SectionClipMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                assets.get_mut(&changed).unwrap().base.base_color = Color::srgb(0.9, 0.0, 0.2);
            }
        },
    );
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    assert_material_fence_withdrawn(app.world(), c);
    assert_material_fence_accepted(app.world(), unrelated);
    for _ in 0..8 {
        app.update();
    }
    for entity in [a, b, c, unrelated] {
        assert_material_fence_accepted(app.world(), entity);
    }
}

#[test]
fn late_release_reservation_mutation_during_layer_restoration_recovers() {
    use crate::viewport::navigation::section_box::crop::ViewportCrop;
    use crate::viewport::presentation::UniformRenderMaterial;
    use crate::viewport::presentation::material::{
        matches_ordinary_variant, same_material_content,
    };
    use bevy::camera::visibility::RenderLayers;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    use viewport_protocol::RenderMode;

    let (mut app, mesh) = material_fence_fixture();
    let a_source = material_fence_source(&mut app);
    let (b_source, uniform) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.add(StandardMaterial {
                double_sided: true,
                cull_mode: None,
                ..default()
            }),
            assets.add(StandardMaterial {
                base_color: Color::srgb(0.4, 0.5, 0.6),
                ..default()
            }),
        )
    };
    app.insert_resource(UniformRenderMaterial(uniform.clone()));
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .render_mode = RenderMode::UniformColor;
    let a = material_fence_occurrence(&mut app, &mesh, &a_source, "/World/ReleaseTrigger");
    let b = material_fence_occurrence(&mut app, &mesh, &b_source, "/World/Released");
    let unrelated_source = material_fence_source(&mut app);
    let unrelated = material_fence_occurrence(
        &mut app,
        &mesh,
        &unrelated_source,
        "/World/ReleaseUnrelated",
    );
    let original_layers = app.world().get::<RenderLayers>(b).cloned();
    assert!(original_layers.is_none());
    for _ in 0..8 {
        app.update();
    }
    assert_material_fence_accepted(app.world(), b);
    assert_material_fence_accepted(app.world(), unrelated);
    let changed = b_source.clone();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut assets: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                assets.get_mut(&changed).unwrap().alpha_mode = AlphaMode::Blend;
            }
        },
    );
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    let (authored_before, template_before) = {
        let assets = app.world().resource::<Assets<StandardMaterial>>();
        (
            assets.get(&b_source).unwrap().clone(),
            assets.get(&uniform).unwrap().clone(),
        )
    };
    let expected_roughness = template_before.perceptual_roughness;
    assert_ne!(expected_roughness, 0.123);
    let authored = b_source.clone();
    let template = uniform.clone();
    app.add_observer(
        move |event: On<Remove<RenderLayers>>,
              bindings: Query<&MeshMaterial3d<StandardMaterial>>,
              mut assets: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == b && !*fired {
                let binding = &bindings
                    .get(b)
                    .expect("ordinary release precedes restoration")
                    .0;
                assert_ne!(*binding, authored);
                assert_ne!(*binding, template);
                *fired = true;
                assets.get_mut(binding).unwrap().perceptual_roughness = 0.123;
            }
        },
    );
    app.world_mut().resource_mut::<ViewportCrop>().clear();
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    let binding = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(b)
        .unwrap()
        .0;
    assert_eq!(
        app.world()
            .resource::<Assets<StandardMaterial>>()
            .get(binding)
            .unwrap()
            .perceptual_roughness,
        0.123
    );
    assert!(!super::material_fence::ordinary_route_current(
        app.world(),
        b
    ));
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .is_excluded(unrelated)
    );
    assert!(super::material_fence::ordinary_route_current(
        app.world(),
        unrelated
    ));
    // The existing geometry retry lane re-prepares the ordinary release. No
    // asset, binding, or pending state is manually repaired by the fixture.
    for _ in 0..8 {
        app.update();
    }
    let world = app.world();
    let projection = world.resource::<SectionClipProjectionState>();
    for entity in [a, b, unrelated] {
        assert!(!projection.is_excluded(entity));
        assert!(!projection.geometry_pending.contains(&entity));
        assert!(!projection.geometry_retry.contains(&entity));
        assert!(!projection.active_materials.contains_key(&entity));
        assert!(!projection.active_entities.contains(&entity));
        assert!(!projection.clipped_entities.contains(&entity));
        assert!(!projection.outside_layers.contains_key(&entity));
        assert!(
            world
                .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
                .is_none()
        );
        assert!(super::material_fence::ordinary_route_current(world, entity));
    }
    assert!(projection.material_boundary.is_none());
    assert_eq!(world.get::<RenderLayers>(b).cloned(), original_layers);
    let binding = &world.get::<MeshMaterial3d<StandardMaterial>>(b).unwrap().0;
    let assets = world.resource::<Assets<StandardMaterial>>();
    assert!(matches_ordinary_variant(
        assets, &b_source, &uniform, binding
    ));
    assert_eq!(
        assets.get(binding).unwrap().perceptual_roughness,
        expected_roughness
    );
    assert!(same_material_content(
        assets.get(&b_source).unwrap(),
        &authored_before
    ));
    assert!(same_material_content(
        assets.get(&uniform).unwrap(),
        &template_before
    ));
}

#[test]
fn late_distinct_source_mutation_with_shared_users_withdraws_only_stale_material() {
    use bevy::camera::visibility::RenderLayers;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    let (mut app, mesh) = material_fence_fixture();
    let a_source = material_fence_source(&mut app);
    let b_source = material_fence_source(&mut app);
    let unrelated_source = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &a_source, "/World/A");
    let b = material_fence_occurrence(&mut app, &mesh, &b_source, "/World/B");
    let c = material_fence_occurrence(&mut app, &mesh, &b_source, "/World/C");
    let unrelated = material_fence_occurrence(&mut app, &mesh, &unrelated_source, "/World/D");
    let original = RenderLayers::layer(3);
    app.world_mut().entity_mut(b).insert(original.clone());
    for _ in 0..8 {
        app.update();
    }
    for entity in [a, b, c, unrelated] {
        assert_material_fence_accepted(app.world(), entity);
    }
    let stable = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(unrelated)
        .unwrap()
        .0
        .clone();
    let changed = b_source.clone();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut materials: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                let mut source = materials.get_mut(&changed).unwrap();
                source.alpha_mode = AlphaMode::Mask(0.35);
                source.base_color = Color::srgb(0.1, 0.2, 0.8);
            }
        },
    );
    // Only A receives a component change. B/C have stable, distinct source
    // identity from A, and the callback edits the value of their shared asset.
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    assert_material_fence_withdrawn(app.world(), c);
    assert_material_fence_accepted(app.world(), unrelated);
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(unrelated)
            .unwrap()
            .0,
        stable
    );
    for _ in 0..8 {
        app.update();
    }
    for entity in [a, b, c, unrelated] {
        assert_material_fence_accepted(app.world(), entity);
    }
    assert_eq!(app.world().get::<RenderLayers>(b), Some(&original));
    assert!(app.world().get::<RenderLayers>(c).is_none());
    let binding = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(b)
        .unwrap();
    let clip = app
        .world()
        .resource::<Assets<SectionClipMaterial>>()
        .get(&binding.0)
        .unwrap();
    assert_eq!(clip.base.alpha_mode, AlphaMode::Mask(0.35));
    assert_eq!(clip.base.base_color, Color::srgb(0.1, 0.2, 0.8));
    // The cap collector additionally requires opaque authored alpha, so this
    // newly qualified masked route cannot be admitted as a cap solid.
    assert_ne!(clip.base.alpha_mode, AlphaMode::Opaque);
}

#[test]
fn late_material_mutation_during_layer_repair_is_caught_before_consumption() {
    run_material_fence_cascade(3);
    run_material_fence_cascade(5);
}

fn run_material_fence_cascade(affected_count: usize) {
    use bevy::camera::visibility::RenderLayers;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    let (mut app, mesh) = material_fence_fixture();
    let sources: Vec<_> = (0..affected_count + 2)
        .map(|_| material_fence_source(&mut app))
        .collect();
    let entities: Vec<_> = sources
        .iter()
        .enumerate()
        .map(|(i, source)| {
            material_fence_occurrence(&mut app, &mesh, source, &format!("/World/M{i}"))
        })
        .collect();
    for _ in 0..8 {
        app.update();
    }
    for &entity in &entities {
        assert_material_fence_accepted(app.world(), entity);
    }
    let a = entities[0];
    let source_b = sources[1].clone();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut materials: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                materials.get_mut(&source_b).unwrap().base_color = Color::srgb(0.3, 0.0, 0.0);
            }
        },
    );
    // B initially has no explicit RenderLayers, so withdrawing it invokes
    // Insert. That observer mutates C, whose withdrawal then mutates D.
    let cascade: Vec<_> = (1..affected_count)
        .map(|index| (entities[index], sources[index + 1].clone()))
        .collect();
    app.add_observer(
        move |event: On<Insert<RenderLayers>>, mut materials: ResMut<Assets<StandardMaterial>>| {
            if let Some((_, next)) = cascade.iter().find(|(entity, _)| *entity == event.entity) {
                materials.get_mut(next).unwrap().base_color = Color::srgb(0.0, 0.3, 0.0);
            }
        },
    );
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    for &entity in &entities[1..=affected_count] {
        assert_material_fence_withdrawn(app.world(), entity);
    }
    if affected_count == 3 {
        assert_material_fence_accepted(app.world(), entities[affected_count + 1]);
    } else {
        // Bounded targeted repair exhausted: all current relevant rows were
        // logically withdrawn before the final callback-capable masks.
        assert_material_fence_withdrawn(app.world(), entities[affected_count + 1]);
    }
    for _ in 0..8 {
        app.update();
    }
    for &entity in &entities {
        assert_material_fence_accepted(app.world(), entity);
    }
    for &entity in &entities {
        assert!(app.world().get::<RenderLayers>(entity).is_none());
    }
}

#[test]
fn material_change_during_original_layer_restoration_withdraws_other_accepted_user() {
    use bevy::camera::visibility::RenderLayers;
    use usd_bevy::route::material::ProjectedSourceMaterial;

    let (mut app, mesh) = material_fence_fixture();
    let source_a = material_fence_source(&mut app);
    let source_b = material_fence_source(&mut app);
    let source_c = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &source_a, "/World/RestoreA");
    let b = material_fence_occurrence(&mut app, &mesh, &source_b, "/World/RestoreB");
    let c = material_fence_occurrence(&mut app, &mesh, &source_c, "/World/RestoreC");
    for _ in 0..8 {
        app.update();
    }
    let changed = source_b.clone();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut materials: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                materials.get_mut(&changed).unwrap().base_color = Color::srgb(0.7, 0.1, 0.1);
            }
        },
    );
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    assert_material_fence_accepted(app.world(), c);
    // B originally had no explicit layer; successful recovery removes the
    // temporary mask. Mutate C from that restoration callback, not a bind.
    let changed = source_c.clone();
    app.add_observer(
        move |event: On<Remove<RenderLayers>>,
              mut materials: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == b && !*fired {
                *fired = true;
                materials.get_mut(&changed).unwrap().alpha_mode = AlphaMode::Blend;
            }
        },
    );
    let mut observed_restore = false;
    for _ in 0..8 {
        app.update();
        if app.world().get::<RenderLayers>(b).is_none() {
            // Inspect the exact update where the callback ran, before another
            // reconciliation has an opportunity to repair C.
            assert_material_fence_withdrawn(app.world(), c);
            observed_restore = true;
            break;
        }
    }
    assert!(
        observed_restore,
        "original layer restoration never completed"
    );
    for _ in 0..8 {
        app.update();
    }
    assert_material_fence_accepted(app.world(), b);
    assert_material_fence_accepted(app.world(), c);
}

#[test]
fn late_material_removal_recreation_and_uncrop_preserve_original_layer() {
    use crate::viewport::navigation::section_box::crop::ViewportCrop;
    use bevy::camera::visibility::RenderLayers;
    use usd_bevy::route::material::ProjectedSourceMaterial;
    let (mut app, mesh) = material_fence_fixture();
    let source_a = material_fence_source(&mut app);
    let source_b = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &source_a, "/World/RemovalA");
    let b = material_fence_occurrence(&mut app, &mesh, &source_b, "/World/RemovalB");
    let original = RenderLayers::layer(5);
    app.world_mut().entity_mut(b).insert(original.clone());
    for _ in 0..8 {
        app.update();
    }
    assert_material_fence_accepted(app.world(), b);
    let removed = source_b.id();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut materials: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                materials.remove(removed);
            }
        },
    );
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    app.world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .insert(
            removed,
            StandardMaterial {
                base_color: Color::srgb(0.2, 0.8, 0.1),
                ..default()
            },
        )
        .expect("same-ID material recreation");
    app.world_mut().resource_mut::<ViewportCrop>().clear();
    for _ in 0..8 {
        app.update();
    }
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(!projection.geometry_pending.contains(&b));
    assert!(!projection.clipped_entities.contains(&b));
    assert_eq!(app.world().get::<RenderLayers>(b), Some(&original));
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(b)
            .unwrap()
            .0,
        source_b
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(b)
            .is_none()
    );
    app.world_mut().despawn(b);
    app.update();
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .geometry_pending
            .contains(&b)
    );
}

#[test]
fn owned_clip_publications_do_not_withdraw_unrelated_accepted_geometry() {
    use usd_bevy::route::material::ProjectedSourceMaterial;
    let (mut app, mesh) = material_fence_fixture();
    let source_a = material_fence_source(&mut app);
    let source_b = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &source_a, "/World/GeneratedA");
    let b = material_fence_occurrence(&mut app, &mesh, &source_b, "/World/GeneratedB");
    for _ in 0..8 {
        app.update();
    }
    let stable = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(b)
        .unwrap()
        .0
        .clone();
    for _ in 0..6 {
        let replacement = material_fence_source(&mut app);
        app.world_mut()
            .entity_mut(a)
            .insert(ProjectedSourceMaterial(replacement));
        app.update();
        assert_material_fence_accepted(app.world(), b);
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<SectionClipMaterial>>(b)
                .unwrap()
                .0,
            stable
        );
    }
}

#[test]
fn pending_material_recovery_after_uncrop_retains_independent_object_section() {
    use crate::viewport::navigation::section_box::{SectionBoxClipPlanes, crop::ViewportCrop};
    use crate::viewport::navigation::selection::SelectionColorMaterial;
    use usd_bevy::route::material::ProjectedSourceMaterial;

    let (mut app, mesh) = material_fence_fixture();
    let source_a = material_fence_source(&mut app);
    let source_b = material_fence_source(&mut app);
    let a = material_fence_occurrence(&mut app, &mesh, &source_a, "/World/SectionA");
    let b = material_fence_occurrence(&mut app, &mesh, &source_b, "/World/SectionB");
    let tint = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.1, 0.6, 0.8),
            ..default()
        });
    app.insert_resource(SelectionColorMaterial(tint));
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = false;
    {
        // Same isolated selection fixture used by the existing clipping tests.
        let mut projection = app.world_mut().resource_mut::<SectionClipProjectionState>();
        projection.selected_meshes.extend([a, b]);
        projection.last_targets = Some(Vec::new());
        projection.last_scene_revision = Some(0);
        projection.last_resident_binding_revision = Some(0);
    }
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = true;
        section.visible = true;
        section.transform = Transform::IDENTITY;
        section.clip_planes = SectionBoxClipPlanes::from_transform(section.transform);
        section.revision += 1;
    }
    for _ in 0..8 {
        app.update();
    }
    for entity in [a, b] {
        assert_material_fence_accepted(app.world(), entity);
        let projection = app.world().resource::<SectionClipProjectionState>();
        let key = projection.active_materials[&entity];
        assert!(key.clipped && key.cropped);
    }
    // Normal selected tint publication is a known owned output write.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = true;
    app.update();
    for entity in [a, b] {
        assert_material_fence_accepted(app.world(), entity);
    }
    let changed = source_b.clone();
    app.add_observer(
        move |event: On<Insert<MeshMaterial3d<SectionClipMaterial>>>,
              mut materials: ResMut<Assets<StandardMaterial>>,
              mut fired: Local<bool>| {
            if event.entity == a && !*fired {
                *fired = true;
                materials.get_mut(&changed).unwrap().alpha_mode = AlphaMode::Blend;
            }
        },
    );
    let replacement = material_fence_source(&mut app);
    app.world_mut()
        .entity_mut(a)
        .insert(ProjectedSourceMaterial(replacement));
    app.update();
    assert_material_fence_withdrawn(app.world(), b);
    app.world_mut().resource_mut::<ViewportCrop>().clear();
    for _ in 0..8 {
        app.update();
    }
    for entity in [a, b] {
        assert_material_fence_accepted(app.world(), entity);
        let projection = app.world().resource::<SectionClipProjectionState>();
        let key = projection.active_materials[&entity];
        assert!(key.clipped && !key.cropped);
    }
}

#[test]
fn clip_uniform_uses_one_shared_box_space_transform() {
    let transform =
        Transform::from_translation(Vec3::new(2.0, 3.0, 4.0)).with_scale(Vec3::splat(8.0));
    let uniform = SectionClipUniform {
        world_to_box: transform.to_matrix().inverse(),
        enabled: 1,
        _padding: Vec3::ZERO,
        ..Default::default()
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
    assert!(!projection.geometry_pending.contains(&entity));
    // Re-inserting the authored asset crosses the material-write boundary
    // during withdrawal/restoration, advancing pick_revision before settling.
    assert!(projection.pick_revision() >= revision);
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
        ..Default::default()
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
        assert_eq!(
            projection.clipped_entities.contains(&entity),
            key.clipped || key.cropped
        );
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

#[test]
fn gizmo_wgsl_parses_as_pure_wgsl_with_both_fragment_entry_points() {
    let source = include_str!("../../../../vendor/bevy_glacial/src/gizmo/gizmo.wgsl");
    assert!(
        !source.contains("#ifdef") && !source.contains("#endif"),
        "gizmo.wgsl must be pure standard WGSL without preprocessor directives"
    );
    let module = wgpu::naga::front::wgsl::parse_str(source)
        .expect("gizmo.wgsl must parse cleanly with naga's WGSL frontend");
    let entry_points: Vec<&str> = module
        .entry_points
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert!(
        entry_points.contains(&"vertex"),
        "gizmo.wgsl must define `vertex` entry point, got {entry_points:?}"
    );
    assert!(
        entry_points.contains(&"fragment"),
        "gizmo.wgsl must define `fragment` entry point, got {entry_points:?}"
    );
    assert!(
        entry_points.contains(&"fragment_occluded"),
        "gizmo.wgsl must define `fragment_occluded` entry point, got {entry_points:?}"
    );
}

fn assert_wesl_imports_precede_declarations(path: &str, source: &str) {
    let mut seen_declaration = false;
    let mut brace_depth = 0usize;
    for (idx, raw_line) in source.lines().enumerate() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if brace_depth == 0 {
            if line.starts_with("import ") || line == "import" {
                assert!(
                    !seen_declaration,
                    "{path}:{} places `import` after top-level declarations",
                    idx + 1
                );
            } else if line.starts_with("struct ")
                || line.starts_with("var<")
                || line.starts_with("var ")
                || line.starts_with("fn ")
                || line.starts_with("alias ")
                || line.starts_with("const ")
                || line.starts_with("override ")
            {
                seen_declaration = true;
            }
        }
        brace_depth = brace_depth
            .saturating_add(line.chars().filter(|&ch| ch == '{').count())
            .saturating_sub(line.chars().filter(|&ch| ch == '}').count());
    }
}

#[test]
fn section_box_clipping_wesl_keeps_all_imports_before_declarations() {
    assert_wesl_imports_precede_declarations(
        "assets/shaders/section_box_clipping.wesl",
        include_str!("../../../../assets/shaders/section_box_clipping.wesl"),
    );
    assert_wesl_imports_precede_declarations(
        "assets/shaders/section_box_clipping_prepass.wesl",
        include_str!("../../../../assets/shaders/section_box_clipping_prepass.wesl"),
    );
}

#[test]
fn overlays_plugin_section_box_clipping_updates_material_specialization_same_frame() {
    use crate::viewport::navigation::camera::CameraMount;
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use crate::viewport::navigation::selection::SelectedTargets;
    use crate::viewport::presentation::{OverlaysPlugin, ViewportEventOutbox};
    use crate::viewport::rendering::governor::ViewQualityGovernor;
    use crate::viewport::stage::StageInfo;
    use bevy::camera::CameraProjectionPlugin;
    use bevy::camera::primitives::Aabb;
    use bevy::camera::visibility::VisibilityPlugin;
    use bevy::gizmos::GizmoPlugin;
    use bevy::pbr::wireframe::WireframeConfig;
    use bevy::pbr::{EntitiesNeedingSpecialization, MaterialPlugin};
    use bevy::prelude::{ClearColor, Cuboid, GlobalTransform, Transform};
    use bevy::transform::TransformPlugin;
    use bevy_glacial::prelude::{GizmoOptions, GroundGrid};
    use usd_bevy::{FallbackMaterialColor, UsdPrimRef};
    use viewport_protocol::{SceneAnchor, SelectionReadModel};

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        TransformPlugin,
        VisibilityPlugin,
        CameraProjectionPlugin,
        GizmoPlugin,
        MaterialPlugin::<StandardMaterial>::default(),
        MaterialPlugin::<SectionClipMaterial>::default(),
        OverlaysPlugin,
    ))
    .init_asset::<Mesh>()
    .init_asset::<Image>()
    .init_asset::<bevy::mesh::skinning::SkinnedMeshInverseBindposes>()
    .init_resource::<ViewportNavigationInput>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<CameraMount>()
    .init_resource::<StageInfo>()
    .init_resource::<SceneAnchorIndex>()
    .init_resource::<SelectedTargets>()
    .init_resource::<ViewportEventOutbox>()
    .init_resource::<ClearColor>()
    .init_resource::<FallbackMaterialColor>()
    .init_resource::<GizmoOptions>()
    .init_resource::<GroundGrid>()
    .init_resource::<WireframeConfig>()
    .init_resource::<ViewQualityGovernor>();

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::from(Cuboid::from_size(Vec3::splat(2.0))));
    let standard_handle = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Box"),
            Mesh3d(mesh_handle),
            MeshMaterial3d(standard_handle.clone()),
            ProjectedSourceMaterial(standard_handle),
            Aabb::from_min_max(Vec3::splat(-1.0), Vec3::splat(1.0)),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
        ))
        .id();
    let anchor = SceneAnchor::active_session("/World/Box");
    app.world_mut()
        .insert_resource(SceneAnchorIndex::from_test_entity(anchor.clone(), entity));
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(anchor.clone()),
            targets: vec![anchor],
        })
        .expect("select box");

    // Frame 1: section box disabled -> entity stays on StandardMaterial.
    app.update();
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_some()
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );

    // Frame 2: enable section box -> coplanar-safe auto-fit strictly encloses
    // the selected cuboid, so it remains on StandardMaterial without clipping.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .section_box
        .enabled = true;
    app.update();
    assert!(app.world().resource::<SectionBoxState>().visible);
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_some(),
        "strictly enclosed auto-fit box must keep StandardMaterial"
    );
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );

    // Frame 3: drag a face inward to intersect the cuboid -> sync_section_box_clipping
    // swaps to SectionClipMaterial and MaterialPlugin specialization checks MUST
    // observe the swap in the same frame.
    {
        use crate::viewport::navigation::section_box::{
            SectionBoxClipPlanes, SectionBoxFace, SectionBoxPoseAuthority, resize_section_box_face,
        };
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        let cut = resize_section_box_face(section.transform, SectionBoxFace::PositiveX, -0.5);
        section.transform = cut;
        section.clip_planes = SectionBoxClipPlanes::from_transform(cut);
        section.pose_authority = SectionBoxPoseAuthority::UserAdjusted;
        section.revision = section.revision.saturating_add(1);
    }
    app.update();
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_some(),
        "intersecting section box cut must bind SectionClipMaterial"
    );
    assert!(
        app.world()
            .resource::<EntitiesNeedingSpecialization<SectionClipMaterial>>()
            .changed
            .contains(&entity),
        "SectionClipMaterial specialization must observe newly bound entity in the same frame"
    );
    assert!(
        app.world()
            .resource::<EntitiesNeedingSpecialization<StandardMaterial>>()
            .removed
            .contains(&entity),
        "StandardMaterial specialization must observe removed component in the same frame"
    );

    // Frame 4: disable section box -> sync_section_box_clipping releases back to StandardMaterial
    // and MaterialPlugin specialization checks MUST observe the release in the same frame so
    // pbr_prepass_pipeline never pairs a StandardMaterial bind group with SectionClipExtension.
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .section_box
        .enabled = false;
    app.update();
    assert!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_some(),
        "section box disable must restore StandardMaterial"
    );
    assert!(
        app.world()
            .resource::<EntitiesNeedingSpecialization<StandardMaterial>>()
            .changed
            .contains(&entity),
        "StandardMaterial specialization must observe restored entity in the same frame"
    );
    assert!(
        app.world()
            .resource::<EntitiesNeedingSpecialization<SectionClipMaterial>>()
            .removed
            .contains(&entity),
        "SectionClipMaterial specialization must observe removed wrapper in the same frame"
    );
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

#[test]
fn fitted_crop_manual_face_cut_preserves_untouched_top_face_and_uncrop_restores_material() {
    use crate::viewport::navigation::section_box::crop::ViewportCrop;
    use crate::viewport::navigation::section_box::{
        SectionBoxClipPlanes, SectionBoxFace, SectionBoxPoseAuthority, resize_section_box_face,
    };
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::PrimitiveTopology;
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::material::ProjectedSourceMaterial;

    let min = Vec3::new(21.241_692, 2.311_925, -10.649_555);
    let max = Vec3::new(21.438_322, 2.42, -10.428_367);

    let mut app = clipping_test_app();
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = false;
        section.visible = false;
    }

    let mut crop = ViewportCrop::default();
    crop.fit(1, min, max).expect("valid mounting plate bounds");
    let fitted_transform = crop.box_pose.transform;
    let fitted_positive_x = fitted_transform.translation.x + fitted_transform.scale.x * 0.5;
    app.insert_resource(crop);

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [min.x, max.y, min.z],
            [max.x, max.y, min.z],
            [max.x, max.y, max.z],
            [min.x, max.y, min.z],
            [max.x, max.y, max.z],
            [min.x, max.y, max.z],
            [min.x, min.y, min.z],
            [max.x, min.y, max.z],
            [max.x, min.y, min.z],
        ],
    );
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh),
            GlobalTransform::IDENTITY,
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            UsdPrimRef {
                path: "/World/MountingPlate".to_owned(),
            },
        ))
        .id();

    for _ in 0..4 {
        app.update();
    }
    {
        let projection = app.world().resource::<SectionClipProjectionState>();
        assert!(!projection.is_excluded(entity));
        assert!(
            projection.keeps_occurrence_point(entity, Vec3::new(21.340_008, max.y, -10.538_961))
        );
        assert!(
            app.world()
                .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
                .is_none(),
            "auto-fitted crop enclosing plate must not wrap entity in SectionClipMaterial"
        );
        assert!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .is_some(),
            "auto-fitted crop enclosing plate must keep StandardMaterial cleanly"
        );
    }

    // Drag the +X face inward by 5 cm so the plate intersects the crop box.
    let inward_displacement = -0.05;
    let cut_transform = resize_section_box_face(
        fitted_transform,
        SectionBoxFace::PositiveX,
        inward_displacement,
    );
    let cut_x = cut_transform.translation.x + cut_transform.scale.x * 0.5;
    assert!(
        (cut_x - (fitted_positive_x + inward_displacement)).abs() < 1.0e-5,
        "manual face drag must move +X plane exactly without extra clearance"
    );
    {
        let mut crop = app.world_mut().resource_mut::<ViewportCrop>();
        crop.box_pose.transform = cut_transform;
        crop.box_pose.clip_planes = SectionBoxClipPlanes::from_transform(cut_transform);
        crop.box_pose.pose_authority = SectionBoxPoseAuthority::UserAdjusted;
        crop.box_pose.revision = crop.box_pose.revision.saturating_add(1);
    }
    for _ in 0..4 {
        app.update();
    }

    {
        let world = app.world();
        let projection = world.resource::<SectionClipProjectionState>();
        assert!(projection.clipped_entities.contains(&entity));
        assert!(projection.crop_candidates.contains(&entity));
        let handle = &world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .expect("manually cut plate must bind SectionClipMaterial")
            .0;
        let clip = world
            .resource::<Assets<SectionClipMaterial>>()
            .get(handle)
            .expect("SectionClipMaterial asset must exist");

        let center_y = min.y * 0.5 + max.y * 0.5;
        let center_z = min.z * 0.5 + max.z * 0.5;
        let inside_cut = Vec3::new(cut_x - 1.0e-3, center_y, center_z);
        let outside_cut = Vec3::new(cut_x + 1.0e-3, center_y, center_z);
        assert!(clip.extension.keeps_world_point(inside_cut));
        assert!(projection.keeps_occurrence_point(entity, inside_cut));
        assert!(!clip.extension.keeps_world_point(outside_cut));
        assert!(!projection.keeps_occurrence_point(entity, outside_cut));

        // The untouched +Y top face retains its coplanar-safe auto-fit clearance
        // across exact and +/-8 ULP perturbations while the manual cut is active.
        let untouched_top = Vec3::new(min.x + 0.05, max.y, center_z);
        assert!(clip.extension.keeps_world_point(untouched_top));
        assert!(projection.keeps_occurrence_point(entity, untouched_top));
        for axis in 0..3 {
            for steps in [-8, 8] {
                let mut perturbed = untouched_top;
                perturbed[axis] = shift_ulp(perturbed[axis], steps);
                assert!(
                    clip.extension.keeps_world_point(perturbed),
                    "untouched top face rejected {steps:+} ULP axis-{axis} perturbation {perturbed:?}"
                );
                assert!(
                    projection.keeps_occurrence_point(entity, perturbed),
                    "occurrence pick rejected {steps:+} ULP axis-{axis} perturbation {perturbed:?}"
                );
            }
        }
    }

    // Uncrop must cleanly restore StandardMaterial and remove SectionClipMaterial.
    app.world_mut().resource_mut::<ViewportCrop>().clear();
    for _ in 0..4 {
        app.update();
    }
    let projection = app.world().resource::<SectionClipProjectionState>();
    assert!(!projection.clipped_entities.contains(&entity));
    assert!(!projection.crop_candidates.contains(&entity));
    assert!(
        app.world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .expect("StandardMaterial must be restored on Uncrop")
            .0,
        source
    );
}
