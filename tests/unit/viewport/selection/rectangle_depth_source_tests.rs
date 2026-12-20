use super::*;

pub(in crate::viewport::navigation::selection::rectangle_visibility) fn fixture_qualification()
-> DepthQualification {
    DepthQualification {
        camera: Entity::PLACEHOLDER,
        camera_layers: RenderLayers::default(),
        camera_layer_tick: None,
        mesh_assets: Tick::new(1),
        material_assets: Tick::new(2),
        parts: Vec::new(),
    }
}

fn part() -> DepthPart {
    DepthPart {
        entity: Entity::PLACEHOLDER,
        anchor: SceneAnchor::active_session("/World/Part"),
        mesh: Handle::<Mesh>::default().id(),
        material: Handle::<StandardMaterial>::default().id(),
        world_from_local: Mat4::IDENTITY,
        layers: RenderLayers::default(),
        double_sided: false,
        ticks: [Some(Tick::new(1)); 5],
    }
}

#[test]
fn new_occluder_changes_complete_population_even_when_candidates_are_unchanged() {
    let before = fixture_qualification();
    let mut after = before.clone();
    after.parts.push(part());
    assert_ne!(before, after);
}

#[test]
fn material_layer_transform_and_asset_changes_invalidate_depth_source() {
    let mut before = fixture_qualification();
    before.parts.push(part());
    let mut after = before.clone();
    after.parts[0].double_sided = true;
    assert_ne!(before, after);
    after = before.clone();
    after.parts[0].layers = RenderLayers::layer(2);
    assert_ne!(before, after);
    after = before.clone();
    after.parts[0].world_from_local = Mat4::from_translation(Vec3::X);
    assert_ne!(before, after);
    after = before.clone();
    after.material_assets = Tick::new(3);
    assert_ne!(before, after);
    after = before.clone();
    after.mesh_assets = Tick::new(4);
    assert_ne!(before, after);
}

#[test]
fn newly_visible_unqualified_mesh_rejects_complete_source() {
    use bevy::ecs::system::SystemState;
    use std::sync::Mutex;
    let mut world = World::new();
    world.insert_resource(Assets::<Mesh>::default());
    world.insert_resource(Assets::<StandardMaterial>::default());
    let mut toggles = DisplayToggles::default();
    toggles.renderer.render_mode = RenderMode::Shaded;
    toggles.renderer.edges = false;
    world.insert_resource(toggles);
    world.insert_resource(VisibilityTrial {
        enabled: true,
        pending: Arc::new(Mutex::new(None)),
    });
    let camera = world
        .spawn((Camera3d::default(), Camera::default(), Msaa::Off))
        .id();
    let index = SceneAnchorIndex::default();
    let mut state = SystemState::<VisibilitySources>::new(&mut world);
    assert!(
        state
            .get(&world)
            .expect("visibility sources initialized")
            .qualify(camera, &index)
            .is_ok()
    );
    world.spawn((
        Mesh3d(Handle::default()),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    assert!(
        state
            .get(&world)
            .expect("visibility sources initialized")
            .qualify(camera, &index)
            .is_err()
    );
}

#[test]
fn extract_request_is_pinned_to_main_thread_for_non_send_live_stage() {
    use bevy::ecs::system::{IntoSystem, System};
    use bevy::render::MainWorld;

    let mut render_world = World::new();
    render_world.insert_resource(MainWorld::default());
    let mut system = IntoSystem::into_system(extract_request);
    system.initialize(&mut render_world);
    assert!(
        !system.is_send(),
        "extract_request accesses NonSend<LiveStage> via Extract<FrameSources> and must stay on the main thread"
    );
}
