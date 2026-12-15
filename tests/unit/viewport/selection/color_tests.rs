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
fn continuous_source_refresh_does_not_restart_large_selection_reconciliation() {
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
    let (source, tint, alternate) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial {
                double_sided: true,
                cull_mode: None,
                ..default()
            }),
        )
    };
    app.insert_resource(SelectionColorMaterial(tint))
        .insert_resource(HoverColorMaterial(Handle::default()));
    let root = app.world_mut().spawn_empty().id();
    let count = MAX_PRESENTATION_ENTITIES_PER_UPDATE * 3;
    let entities: Vec<_> = (0..count)
        .map(|_| {
            app.world_mut()
                .spawn((
                    Mesh3d::default(),
                    MeshMaterial3d(source.clone()),
                    ProjectedSourceMaterial(source.clone()),
                    ChildOf(root),
                ))
                .id()
        })
        .collect();
    let anchor = SceneAnchor::active_session("/World/Color");
    app.insert_resource(SceneAnchorIndex::from_test_entity(anchor.clone(), root));
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: Some(anchor.clone()),
            targets: vec![anchor],
        })
        .unwrap();
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .selection
        .color_change_enabled = true;
    for frame in 0..16 {
        let handle = if frame % 2 == 0 {
            alternate.clone()
        } else {
            source.clone()
        };
        app.world_mut().entity_mut(entities[0]).insert((
            ProjectedSourceMaterial(handle.clone()),
            MeshMaterial3d(handle),
        ));
        app.update();
        assert!(
            app.world()
                .resource::<SelectionColorOverrideState>()
                .last_affected_entities
                <= MAX_PRESENTATION_ENTITIES_PER_UPDATE
        );
    }
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert_eq!(state.applied_owners.len(), count);
    assert!(
        entities
            .iter()
            .all(|entity| app.world().get::<SelectionColorOverride>(*entity).is_some())
    );
}

fn ordinary_hover_fixture(
    count: usize,
) -> (App, Vec<Entity>, [SceneAnchor; 2], Handle<StandardMaterial>) {
    use crate::viewport::navigation::selection::{
        register_selection_projection_observers, sync_selected_renderable_projection,
    };
    use bevy::asset::{AssetApp, AssetPlugin};
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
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
    let (source, selection, hover) = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial::default()),
            assets.add(StandardMaterial::default()),
        )
    };
    app.insert_resource(SelectionColorMaterial(selection))
        .insert_resource(HoverColorMaterial(hover));
    let a = app.world_mut().spawn_empty().id();
    let b = app.world_mut().spawn_empty().id();
    let anchors = [
        SceneAnchor::active_session("/Fixture/A"),
        SceneAnchor::active_session("/Fixture/B"),
    ];
    app.insert_resource(SceneAnchorIndex::from_test_entities(
        anchors.iter().cloned().zip([a, b]).collect(),
    ));
    let mut deep = a;
    for _ in 0..40 {
        deep = app.world_mut().spawn(ChildOf(deep)).id();
    }
    let entities: Vec<_> = (0..count)
        .map(|i| {
            let parent = if i == 0 {
                deep
            } else if i < count / 2 {
                a
            } else {
                b
            };
            app.world_mut()
                .spawn((
                    Mesh3d::default(),
                    MeshMaterial3d(source.clone()),
                    ProjectedSourceMaterial(source.clone()),
                    ChildOf(parent),
                ))
                .id()
        })
        .collect();
    {
        let mut settings = app.world_mut().resource_mut::<ViewerSettingsState>();
        settings.0.selection.color_change_enabled = false;
        settings.0.selection.hover_color_change_enabled = true;
    }
    app.update();
    (app, entities, anchors, source)
}

fn assert_ordinary_work_budget(app: &App) {
    let state = app.world().resource::<SelectionColorOverrideState>();
    let work = state.last_work;
    let budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    assert!(work.hover_steps <= budget, "{work:?}");
    assert_eq!(
        work.hover_discovery_steps + work.hover_cleanup_steps + work.hover_ancestry_steps,
        work.hover_steps,
        "{work:?}"
    );
    assert!(work.retirement_checks <= 64, "{work:?}");
    assert!(work.material_mismatches <= work.audit_examined, "{work:?}");
    assert!(work.priority_attempts <= 1, "{work:?}");
    assert!(work.selection_delta_examined <= budget, "{work:?}");
    assert!(work.audit_examined <= budget, "{work:?}");
    assert!(work.backlog <= budget, "{work:?}");
    assert!(state.last_affected_entities <= budget, "{work:?}");
    assert_eq!(
        work.refresh_examined + work.direct_attempts,
        state.last_affected_entities
    );
}

fn settle_ordinary_color(app: &mut App, frames: usize) {
    for _ in 0..frames {
        app.update();
        assert_ordinary_work_budget(app);
    }
}

fn ordinary_material(world: &World, entity: Entity) -> &StandardMaterial {
    let handle = &world
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0;
    world
        .resource::<Assets<StandardMaterial>>()
        .get(handle)
        .unwrap()
}

#[test]
fn wide_and_deep_unselected_hover_discovery_is_bounded_and_supersedes_cleanly() {
    let (mut app, entities, anchors, source) = ordinary_hover_fixture(2304);
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    app.update();
    assert_ordinary_work_budget(&app);
    assert!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .hover_discovery
            .is_some()
    );
    // Supersede a wide/deep in-flight traversal. No selection is needed to
    // discover an ordinary hovered subtree.
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[1].clone());
    settle_ordinary_color(&mut app, 64);
    let expected_color = color_from_rgb8(
        app.world()
            .resource::<ViewerSettingsState>()
            .selection()
            .hover_color,
    );
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert_eq!(state.applied_owners.len(), entities.len() / 2);
    for (i, entity) in entities.iter().enumerate() {
        if i >= entities.len() / 2 {
            assert_eq!(
                state.applied_owners.get(entity),
                Some(&PresentationOwner::Hover)
            );
            assert_eq!(
                ordinary_material(app.world(), *entity).base_color,
                expected_color
            );
        } else {
            assert!(app.world().get::<SelectionColorOverride>(*entity).is_none());
            assert_eq!(
                app.world()
                    .get::<MeshMaterial3d<StandardMaterial>>(*entity)
                    .unwrap()
                    .0,
                source
            );
        }
    }
    // Exercise the deep branch to completion, then retire all hover rows.
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    settle_ordinary_color(&mut app, 64);
    assert_eq!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .applied_owners
            .get(&entities[0]),
        Some(&PresentationOwner::Hover)
    );
    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    settle_ordinary_color(&mut app, 64);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert!(state.hovered_meshes.is_empty() && state.applied_order.is_empty());
    assert_eq!(state.last_affected_entities, 0);
    assert_eq!(state.last_work.hover_steps, 0);
    assert_eq!(state.last_work.audit_examined, 0);
    assert!(entities.iter().all(|entity| {
        app.world().get::<SelectionColorOverride>(*entity).is_none()
            && app
                .world()
                .get::<MeshMaterial3d<StandardMaterial>>(*entity)
                .unwrap()
                .0
                == source
    }));
}

#[test]
fn ordinary_source_bursts_coalesce_and_latest_same_id_materials_converge() {
    use bevy::asset::AssetEvent;
    use bevy::ecs::message::Messages;
    let (mut app, entities, anchors, source) = ordinary_hover_fixture(2048);
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    settle_ordinary_color(&mut app, 64);
    let changed = &entities[..768];
    let replacements: Vec<_> = {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        changed
            .iter()
            .map(|_| {
                materials.add(StandardMaterial {
                    double_sided: true,
                    cull_mode: None,
                    ..default()
                })
            })
            .collect()
    };
    for (&entity, handle) in changed.iter().zip(&replacements) {
        app.world_mut().entity_mut(entity).insert((
            ProjectedSourceMaterial(handle.clone()),
            MeshMaterial3d(handle.clone()),
        ));
    }
    app.update();
    assert_ordinary_work_budget(&app);
    let work = app
        .world()
        .resource::<SelectionColorOverrideState>()
        .last_work;
    assert!(work.source_notifications >= changed.len());
    assert!(work.coalesced_admissions > 0);
    // Keep changing one early member while the overflow sweep advances.
    for i in 0..24 {
        let handle = if i % 2 == 0 {
            source.clone()
        } else {
            replacements[0].clone()
        };
        app.world_mut().entity_mut(changed[0]).insert((
            ProjectedSourceMaterial(handle.clone()),
            MeshMaterial3d(handle),
        ));
        app.update();
        assert_ordinary_work_budget(&app);
    }
    settle_ordinary_color(&mut app, 32);
    assert!(
        changed
            .iter()
            .all(|entity| ordinary_material(app.world(), *entity).double_sided)
    );
    // Modify distinct authored assets without replacing their IDs. The live
    // dependency audit must converge even if notifications expire or are
    // interleaved with derived publication events.
    {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        for handle in &replacements {
            let mut material = assets.get_mut(handle).unwrap();
            material.alpha_mode = AlphaMode::Mask(0.35);
            material.base_color.set_alpha(0.7);
        }
    }
    {
        let mut events = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<StandardMaterial>>>();
        for handle in &replacements {
            events.write(AssetEvent::Modified { id: handle.id() });
        }
    }
    let mut mismatches = 0;
    for _ in 0..64 {
        app.update();
        assert_ordinary_work_budget(&app);
        mismatches += app
            .world()
            .resource::<SelectionColorOverrideState>()
            .last_work
            .material_mismatches;
    }
    assert!(
        mismatches > 0,
        "same-ID material changes must be detected by the audit"
    );
    for entity in changed {
        let material = ordinary_material(app.world(), *entity);
        assert_eq!(material.alpha_mode, AlphaMode::Mask(0.35));
        assert!(material.double_sided && material.cull_mode.is_none());
    }
    // Legacy direct mutation emits no component Insert. The bounded live
    // route audit must still catch the changed source identity.
    app.world_mut()
        .get_mut::<ProjectedSourceMaterial>(changed[0])
        .unwrap()
        .0 = source.clone();
    settle_ordinary_color(&mut app, 32);
    let material = ordinary_material(app.world(), changed[0]);
    assert_eq!(material.alpha_mode, AlphaMode::Opaque);
    assert!(!material.double_sided);
    assert_eq!(
        app.world()
            .get::<ProjectedSourceMaterial>(changed[0])
            .unwrap()
            .0,
        source
    );
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(state.source_refresh.is_empty());
    assert!(!state.is_pending());
    assert_eq!(state.last_affected_entities, 0);
}

#[test]
fn unrelated_topology_does_not_restart_stable_hover_or_clear_highlighting() {
    let (mut app, entities, anchors, source) = ordinary_hover_fixture(2048);
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    settle_ordinary_color(&mut app, 64);
    let root = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[1])
        .unwrap();
    let generation = app
        .world()
        .resource::<SelectionColorOverrideState>()
        .hover_generation;
    let stable = entities[1];
    let binding = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(stable)
        .unwrap()
        .0
        .clone();
    for _ in 0..32 {
        app.world_mut().spawn((
            Mesh3d::default(),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            ChildOf(root),
        ));
        app.update();
        assert_ordinary_work_budget(&app);
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert!(state.last_work.hover_topology_notifications > 0);
        assert_eq!(state.last_work.hover_topology_relevant, 0);
        assert_eq!(state.hover_generation, generation);
        assert_eq!(state.last_work.hover_steps, 0);
        assert_eq!(state.last_affected_entities, 0);
        assert!(!state.is_pending());
        assert!(state.is_hovered(stable));
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(stable)
                .unwrap()
                .0,
            binding
        );
    }
}

#[test]
fn same_root_repair_admits_additions_and_reparents_without_invalidating_valid_members() {
    let (mut app, entities, anchors, source) = ordinary_hover_fixture(2304);
    let a = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[0])
        .unwrap();
    let b = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[1])
        .unwrap();
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    settle_ordinary_color(&mut app, 64);
    let generation = app
        .world()
        .resource::<SelectionColorOverrideState>()
        .hover_generation;
    let stable = entities[1];
    let deep = app.world().get::<ChildOf>(entities[0]).unwrap().0;
    let incoming = entities[entities.len() - 1];
    // Move the entire deep branch out; move an ordinary leaf in; add a new leaf.
    app.world_mut().entity_mut(deep).insert(ChildOf(b));
    app.world_mut().entity_mut(incoming).insert(ChildOf(a));
    let added = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            ChildOf(a),
        ))
        .id();
    for frame in 0..64 {
        // Both unrelated loading and a small burst of related additions
        // occur while the same-root repair is still in progress.
        let parent = if frame < 8 && frame % 2 == 0 { a } else { b };
        app.world_mut().spawn((
            Mesh3d::default(),
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source.clone()),
            ChildOf(parent),
        ));
        app.update();
        assert_ordinary_work_budget(&app);
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert_eq!(state.hover_generation, generation);
        assert!(
            state.is_hovered(stable),
            "unaffected member must not flicker"
        );
    }
    settle_ordinary_color(&mut app, 64);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert!(state.is_hovered(added) && state.is_hovered(incoming));
    assert!(!state.is_hovered(entities[0]));
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entities[0])
            .unwrap()
            .0,
        source
    );
    assert!(
        app.world()
            .get::<SelectionColorOverride>(entities[0])
            .is_none()
    );
    assert!(app.world().get::<SelectionColorOverride>(added).is_some());
    assert!(
        app.world()
            .get::<SelectionColorOverride>(incoming)
            .is_some()
    );
    // A real despawn retires stale membership and its dependency route.
    app.world_mut().despawn(added);
    settle_ordinary_color(&mut app, 64);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert!(!state.hovered_meshes.contains_key(&added));
    assert!(!state.hover_nodes.contains_key(&added));
    assert!(!state.applied_owners.contains_key(&added));
}

#[test]
fn reparented_active_discovery_branch_does_not_publish_new_stale_members() {
    let (mut app, _, anchors, source) = ordinary_hover_fixture(2);
    let a = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[0])
        .unwrap();
    let b = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[1])
        .unwrap();
    let branch = app.world_mut().spawn(ChildOf(a)).id();
    let leaves: Vec<_> = (0..2048)
        .map(|_| {
            app.world_mut()
                .spawn((
                    Mesh3d::default(),
                    MeshMaterial3d(source.clone()),
                    ProjectedSourceMaterial(source.clone()),
                    ChildOf(branch),
                ))
                .id()
        })
        .collect();
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    app.update();
    assert_ordinary_work_budget(&app);
    let state = app.world().resource::<SelectionColorOverrideState>();
    let before: HashSet<_> = leaves
        .iter()
        .copied()
        .filter(|entity| state.is_hovered(*entity))
        .collect();
    assert!(!before.is_empty() && before.len() < leaves.len());
    app.world_mut().entity_mut(branch).insert(ChildOf(b));
    for _ in 0..4 {
        app.update();
        assert_ordinary_work_budget(&app);
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert!(
            leaves
                .iter()
                .filter(|entity| state.is_hovered(**entity))
                .all(|entity| before.contains(entity))
        );
    }
    settle_ordinary_color(&mut app, 96);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert!(leaves.iter().all(|entity| {
        !state.is_hovered(*entity)
            && app
                .world()
                .get::<MeshMaterial3d<StandardMaterial>>(*entity)
                .unwrap()
                .0
                == source
    }));
}

#[test]
fn directly_hovered_mesh_gets_priority_over_bulk_cleanup_and_stage_supersession() {
    let (mut app, entities, anchors, source) = ordinary_hover_fixture(4096);
    let a = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[0])
        .unwrap();
    let b = app
        .world()
        .resource::<SceneAnchorIndex>()
        .resolve(&anchors[1])
        .unwrap();
    let leaf = entities[entities.len() - 1];
    let leaf_anchor = SceneAnchor::active_session("/Fixture/B/Direct");
    app.insert_resource(SceneAnchorIndex::from_test_entities(
        [
            (anchors[0].clone(), a),
            (anchors[1].clone(), b),
            (leaf_anchor.clone(), leaf),
        ]
        .into_iter()
        .collect(),
    ));
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..default()
    });
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    app.update();
    assert!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .hover_discovery
            .is_some()
    );
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(leaf_anchor);
    app.update();
    assert_ordinary_work_budget(&app);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert_eq!(state.last_work.priority_attempts, 1);
    assert_eq!(
        state.applied_owners.get(&leaf),
        Some(&PresentationOwner::Hover)
    );
    settle_ordinary_color(&mut app, 64);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert_eq!(state.applied_owners.len(), 1);
    assert_eq!(state.hovered_meshes.len(), 1);
    assert_eq!(state.hover_nodes.len(), 1);
    assert!(
        entities
            .iter()
            .copied()
            .filter(|entity| *entity != leaf)
            .all(|entity| {
                app.world()
                    .get::<MeshMaterial3d<StandardMaterial>>(entity)
                    .unwrap()
                    .0
                    == source
            })
    );
}

#[test]
fn ordinary_derived_publication_retirement_and_unrelated_bursts_do_not_feed_refresh() {
    use bevy::asset::AssetEvent;
    use bevy::ecs::message::Messages;
    let (mut app, entities, anchors, _source) = ordinary_hover_fixture(2048);
    let hovered = &entities[..entities.len() / 2];
    let sources: Vec<_> = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        hovered
            .iter()
            .map(|_| {
                assets.add(StandardMaterial {
                    double_sided: true,
                    cull_mode: None,
                    alpha_mode: AlphaMode::Mask(0.25),
                    ..default()
                })
            })
            .collect()
    };
    for (&entity, source) in hovered.iter().zip(&sources) {
        app.world_mut().entity_mut(entity).insert((
            ProjectedSourceMaterial(source.clone()),
            MeshMaterial3d(source.clone()),
        ));
    }
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    settle_ordinary_color(&mut app, 96);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert_eq!(state.last_affected_entities, 0);
    assert_eq!(state.last_work.cached_variants, hovered.len());
    let held = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(hovered[0])
        .unwrap()
        .0
        .clone();
    assert!(state.variants.owns(&held));
    // Generate actual unrelated StandardMaterial publications, then provide
    // a large burst of derived-ID messages as a deterministic adversarial mix.
    let unrelated: Vec<_> = {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (0..768)
            .map(|_| assets.add(StandardMaterial::default()))
            .collect()
    };
    {
        let mut events = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<StandardMaterial>>>();
        for _ in 0..768 {
            events.write(AssetEvent::Modified { id: held.id() });
        }
        for handle in &unrelated {
            events.write(AssetEvent::Added { id: handle.id() });
        }
    }
    for _ in 0..8 {
        app.update();
        assert_ordinary_work_budget(&app);
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert!(!state.is_pending());
        assert_eq!(state.last_affected_entities, 0);
        assert_eq!(state.last_work.material_mismatches, 0);
    }
    // Same-ID authored edits still change the qualified derived output.
    for source in &sources {
        app.world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(source)
            .unwrap()
            .alpha_mode = AlphaMode::Mask(0.65);
    }
    settle_ordinary_color(&mut app, 64);
    assert!(
        hovered
            .iter()
            .all(|&entity| ordinary_material(app.world(), entity).alpha_mode
                == AlphaMode::Mask(0.65))
    );
    assert!(
        !app.world()
            .resource::<SelectionColorOverrideState>()
            .is_pending()
    );
    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    settle_ordinary_color(&mut app, 96);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert!(!state.is_pending());
    assert!(
        state.variants.owns(&held),
        "external strong reference protects retirement"
    );
    assert_eq!(state.last_work.cached_variants, 1);
    drop(held);
    drop(unrelated);
    settle_ordinary_color(&mut app, 32);
    let state = app.world().resource::<SelectionColorOverrideState>();
    assert_eq!(state.last_work.cached_variants, 0);
    assert_eq!(state.last_affected_entities, 0);
    assert!(!state.is_pending());
}

#[test]
fn removed_source_binding_does_not_promote_derived_tint_to_restoration_authority() {
    let (mut app, entities, anchors, source) = ordinary_hover_fixture(2);
    {
        let mut assets = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let mut material = assets.get_mut(&source).unwrap();
        material.double_sided = true;
        material.cull_mode = None;
    }
    let entity = entities[0];
    app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
    settle_ordinary_color(&mut app, 16);
    let binding = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .unwrap()
        .0
        .clone();
    assert!(
        app.world()
            .resource::<SelectionColorOverrideState>()
            .variants
            .owns(&binding)
    );
    app.world_mut()
        .entity_mut(entity)
        .remove::<ProjectedSourceMaterial>();
    settle_ordinary_color(&mut app, 16);
    assert_eq!(
        app.world().get::<SelectionBaseMaterial>(entity).unwrap().0,
        source
    );
    app.world_mut().resource_mut::<HoveredTarget>().anchor = None;
    settle_ordinary_color(&mut app, 16);
    assert_eq!(
        app.world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
    assert!(app.world().get::<ProjectedSourceMaterial>(entity).is_none());
    assert!(app.world().get::<SelectionColorOverride>(entity).is_none());
}

#[test]
#[ignore = "CPU-only opt-in measurement; run on the qualified local workspace"]
fn measure_ordinary_hover_discovery_and_convergence() {
    use std::time::{Duration, Instant};
    for count in [1_000usize, 10_000, 100_000] {
        // Exactly half the fixture lies under the hovered root, including a
        // deep branch. Setup and test-side assertions are outside frame timing.
        let (mut app, entities, anchors, _) = ordinary_hover_fixture(count * 2);
        app.world_mut().resource_mut::<HoveredTarget>().anchor = Some(anchors[0].clone());
        let start = Instant::now();
        let mut first = None;
        let mut max_frame = Duration::ZERO;
        let mut total_steps = 0;
        let mut total_attempts = 0;
        let mut peak_backlog = 0;
        let mut updates = 0;
        let max_updates = count * 8 / MAX_PRESENTATION_ENTITIES_PER_UPDATE + 128;
        for _ in 0..max_updates {
            let frame = Instant::now();
            app.update();
            max_frame = max_frame.max(frame.elapsed());
            updates += 1;
            assert_ordinary_work_budget(&app);
            let state = app.world().resource::<SelectionColorOverrideState>();
            total_steps += state.last_work.hover_steps;
            total_attempts += state.last_affected_entities;
            peak_backlog = peak_backlog.max(state.last_work.backlog);
            if first.is_none() && !state.applied_owners.is_empty() {
                first = Some(start.elapsed());
            }
            if !state.is_pending() && state.applied_owners.len() == count {
                break;
            }
        }
        let elapsed = start.elapsed();
        let state = app.world().resource::<SelectionColorOverrideState>();
        assert!(!state.is_pending() && state.applied_owners.len() == count);
        assert!(
            entities[..count]
                .iter()
                .all(|entity| state.is_hovered(*entity))
        );
        eprintln!(
            "hover count={count} updates={updates} first={first:?} elapsed={elapsed:?} max_update={max_frame:?} discovery_cleanup_steps={total_steps} attempts={total_attempts} peak_backlog={peak_backlog} cached_variants={}",
            state.last_work.cached_variants
        );
    }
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
