use std::thread;
use std::time::Duration;

use bevy::camera::{RenderTarget, ScalingMode};
use bevy::core_pipeline::tonemapping::Tonemapping;
use bevy::mesh::VertexAttributeValues;
use bevy::render::gpu_readback::{Readback, ReadbackComplete};
use bevy::render::pipelined_rendering::PipelinedRenderingPlugin;
use bevy::window::ExitCondition;

use super::*;
use crate::viewport::rendering::offscreen::new_offscreen_image;

const SIZE: u32 = 256;
const GROUP_A: &str = "/World/A";
const GROUP_B: &str = "/World/B";
const OCCLUDED: &str = "/World/Occluded";
const PARENT: &str = "/World";

#[derive(Resource, Default)]
struct OutlineFrame {
    pixels: Vec<u8>,
    sequence: u64,
}

#[test]
#[ignore = "requires an available GPU renderer"]
fn selection_outline_gpu_preserves_coincident_nested_and_recovering_groups() {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
            .build()
            .disable::<bevy::winit::WinitPlugin>()
            .disable::<PipelinedRenderingPlugin>()
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: ExitCondition::DontExit,
                ..default()
            }),
    )
    .add_plugins(SelectionOutlinePlugin)
    .init_resource::<OutlineFrame>()
    .init_resource::<SelectedTargets>()
    .init_resource::<SelectedRenderableProjection>()
    .init_resource::<SelectionBoundaryFallback>()
    .init_resource::<SelectionOutlineState>()
    .init_resource::<SelectionColorOverrideState>()
    .init_resource::<ViewerSettingsState>()
    .init_resource::<HoveredTarget>()
    .add_systems(
        Update,
        (
            sync_selected_renderable_projection,
            sync_selection_outlines,
            sync_selection_boundary_fallback,
            sync_selection_color_overrides,
        )
            .chain(),
    );
    register_selection_projection_observers(&mut app);

    let world = app.world_mut();
    let output = world
        .resource_mut::<Assets<Image>>()
        .add(new_offscreen_image(SIZE, SIZE));
    let camera = world
        .spawn((
            Camera3d::default(),
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: 8.0,
                },
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_xyz(0.0, 0.0, 10.0),
            RenderTarget::Image(output.clone().into()),
            Tonemapping::None,
            Msaa::Sample4,
        ))
        .id();
    world.spawn(Readback::texture(output)).observe(
        |mut event: On<ReadbackComplete>, mut frame: ResMut<OutlineFrame>| {
            frame.pixels = std::mem::take(&mut event.event_mut().data);
            frame.sequence += 1;
        },
    );
    let original = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.3, 0.3, 0.3),
            unlit: true,
            ..default()
        });
    let configured_color = world
        .resource::<ViewerSettingsState>()
        .selection()
        .selection_color;
    let tint = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: color_from_rgb8(configured_color),
            unlit: true,
            ..default()
        });
    world.insert_resource(SelectionColorMaterial(tint.clone()));
    world.insert_resource(HoverColorMaterial(Handle::default()));
    let parent = world
        .spawn((Transform::default(), Visibility::Inherited))
        .id();
    let a = world
        .spawn((Transform::default(), Visibility::Inherited, ChildOf(parent)))
        .id();
    let b = world
        .spawn((Transform::default(), Visibility::Inherited, ChildOf(parent)))
        .id();
    let occluded = world
        .spawn((Transform::default(), Visibility::Inherited))
        .id();
    let left = plate(
        world,
        a,
        &original,
        Vec2::new(-1.25, 0.0),
        Vec2::new(1.5, 2.0),
    );
    let right = plate(
        world,
        a,
        &original,
        Vec2::new(0.25, 0.0),
        Vec2::new(1.5, 2.0),
    );
    let neighbor = plate(
        world,
        b,
        &original,
        Vec2::new(0.5, 0.5),
        Vec2::new(3.0, 2.0),
    );
    let rear = plate(
        world,
        occluded,
        &original,
        Vec2::new(0.60, -0.75),
        Vec2::new(0.20, 0.15),
    );
    world.get_mut::<Transform>(rear).unwrap().translation.z = -0.1;
    world.insert_resource(SceneAnchorIndex::from_test_entities(vec![
        (SceneAnchor::active_session(PARENT), parent),
        (SceneAnchor::active_session(GROUP_A), a),
        (SceneAnchor::active_session(GROUP_B), b),
        (SceneAnchor::active_session(OCCLUDED), occluded),
    ]));

    while app.plugins_state() == bevy::app::PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
        thread::sleep(Duration::from_millis(2));
    }
    app.finish();
    app.cleanup();

    select(&mut app, &[GROUP_A, GROUP_B, OCCLUDED]);
    let first = capture(&mut app, &[GROUP_A, GROUP_B, OCCLUDED], &[]);
    assert!(
        outline_near(&first, 64, 128),
        "A's exclusive exterior is missing"
    );
    assert!(
        outline_near(&first, 192, 112),
        "B's exclusive exterior is missing"
    );
    assert!(
        outline_near(&first, 160, 128),
        "A's edge in the overlap is missing"
    );
    assert!(
        outline_near(&first, 96, 128),
        "B's edge in the overlap is missing"
    );
    assert!(
        !outline_near(&first, 112, 148),
        "A's internal child seam is outlined"
    );
    assert!(
        !outline_near(&first, 144, 152),
        "outline leaked through the nearer plate"
    );

    select(&mut app, &[GROUP_B, GROUP_A, OCCLUDED]);
    let reverse = capture(&mut app, &[GROUP_B, GROUP_A, OCCLUDED], &[]);
    assert!(
        first
            .chunks_exact(4)
            .map(is_outline)
            .eq(reverse.chunks_exact(4).map(is_outline)),
        "reversing explicit selection changed the contour pixels"
    );

    select(&mut app, &[PARENT]);
    let parent_only = capture(&mut app, &[PARENT], &[]);
    assert!(outline_near(&parent_only, 64, 128));
    assert!(outline_near(&parent_only, 192, 112));
    assert!(!outline_near(&parent_only, 96, 128));
    select(&mut app, &[PARENT, GROUP_B]);
    let nested = capture(&mut app, &[PARENT, GROUP_B], &[]);
    assert!(outline_near(&nested, 64, 128));
    assert!(outline_near(&nested, 192, 112));
    assert!(
        outline_near(&nested, 96, 128),
        "nested child contour is missing"
    );

    select(&mut app, &[GROUP_A, GROUP_B]);
    capture(&mut app, &[GROUP_A, GROUP_B], &[]);
    let tag = app
        .world()
        .get::<MeshTag>(left)
        .expect("attached mask tag")
        .clone();
    app.world_mut().entity_mut(left).remove::<MeshTag>();
    let fallback = capture(&mut app, &[GROUP_B], &[GROUP_A]);
    assert!(
        !outline_near(&fallback, 64, 128),
        "incomplete mask was composited"
    );
    assert!(
        outline_near(&fallback, 192, 112),
        "independent group lost its contour"
    );
    for (entity, x, y) in [(left, 80, 148), (right, 128, 148)] {
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .unwrap()
                .0,
            tint
        );
        let pixel = pixel(&fallback, x, y);
        assert!(
            pixel[2] > 170 && pixel[1] > 120 && pixel[0] < 100,
            "fallback tint pixel {pixel:?}"
        );
    }

    app.world_mut().entity_mut(left).insert(tag);
    let recovered = capture(&mut app, &[GROUP_A, GROUP_B], &[]);
    assert!(outline_near(&recovered, 64, 128));
    for entity in [left, right] {
        assert_eq!(
            app.world()
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .unwrap()
                .0,
            original
        );
    }

    // The unselected red rear plate independently confirms scene visibility.
    let rear_material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(0.9, 0.02, 0.02),
            unlit: true,
            ..default()
        });
    app.world_mut()
        .entity_mut(rear)
        .insert(MeshMaterial3d(rear_material));
    check_close_depth(
        &mut app,
        camera,
        [a, b],
        rear,
        "orthographic",
        [0.0003, 0.0006, 0.001],
    );
    app.world_mut()
        .get_mut::<Transform>(rear)
        .unwrap()
        .translation
        .z = -0.1;
    app.world_mut().entity_mut(camera).insert((
        Transform::from_xyz(0.7, 1.3, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
        Projection::Perspective(PerspectiveProjection::default()),
    ));
    select(&mut app, &[GROUP_A]);
    for samples in [Msaa::Sample4, Msaa::Off] {
        app.world_mut().entity_mut(camera).insert(samples);
        let tilted = capture(&mut app, &[GROUP_A], &[]);
        let interior_strokes = (90..155)
            .flat_map(|y| (90..167).map(move |x| (x, y)))
            .filter(|&(x, y)| is_outline(pixel(&tilted, x, y)))
            .count();
        assert_eq!(
            interior_strokes, 0,
            "false interior strokes with {samples:?}"
        );
        println!("coplanar tilted {samples:?}: {interior_strokes} interior stroke pixels");
        if let Some(directory) = std::env::var_os("USDHUB_OUTLINE_GPU_EVIDENCE") {
            let path = std::path::PathBuf::from(directory).join(format!("tilted-{samples:?}.rgba"));
            std::fs::write(path, &tilted).expect("save the overlap readback fixture");
        }
        let world = app.world();
        let view = world.get::<Camera>(camera).unwrap();
        let transform = world.get::<GlobalTransform>(camera).unwrap();
        for x in [-0.5, 0.0, 0.5] {
            for y in [-0.1, 0.2, 0.5] {
                let point = view
                    .world_to_viewport(transform, Vec3::new(x, y, 0.0))
                    .unwrap();
                assert!(
                    !outline_near(&tilted, point.x as u32, point.y as u32),
                    "coplanar precision created a false contour at world {x}, {y}, viewport {point:?} with {samples:?}"
                );
            }
        }
    }

    check_close_depth(
        &mut app,
        camera,
        [a, b],
        rear,
        "perspective",
        [0.00001, 0.00003, 0.001],
    );

    // In a coplanar group route a newly nearer contributor invalidates the
    // geometric proof. The group must retire its outline and use color until
    // that proof becomes valid again.
    app.world_mut().entity_mut(camera).insert((
        Transform::from_xyz(0.7, 1.3, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
        Projection::Perspective(PerspectiveProjection::default()),
        Msaa::Sample4,
    ));
    app.world_mut()
        .get_mut::<Transform>(rear)
        .unwrap()
        .translation
        .z = -0.1;
    select(&mut app, &[GROUP_A, GROUP_B]);
    for samples in [Msaa::Sample4, Msaa::Off] {
        app.world_mut().entity_mut(camera).insert(samples);
        capture(&mut app, &[GROUP_A, GROUP_B], &[]);
        // Change the position data of the same handle. An obsolete cached
        // asset extent would incorrectly keep both biased masks admitted.
        set_mesh_local_depth(app.world_mut(), rear, 0.10001);
        let ambiguous = capture(&mut app, &[], &[GROUP_A, GROUP_B]);
        assert!(!ambiguous.chunks_exact(4).any(is_outline));
        for world_point in [Vec3::new(-1.5, 0.0, 0.0), Vec3::new(1.5, 0.5, 0.0)] {
            let point = project(app.world(), camera, world_point);
            let tint_pixel = pixel(&ambiguous, point.x as u32, point.y as u32);
            assert!(
                tint_pixel[2] > 170 && tint_pixel[1] > 120 && tint_pixel[0] < 100,
                "nearer contributor {samples:?}: missing configured tint at {point:?}: {tint_pixel:?}"
            );
        }
        for entity in [left, right, neighbor] {
            assert_eq!(
                app.world()
                    .get::<MeshMaterial3d<StandardMaterial>>(entity)
                    .unwrap()
                    .0,
                tint
            );
        }
        set_mesh_local_depth(app.world_mut(), rear, 0.0);
        let recovered = capture(&mut app, &[GROUP_A, GROUP_B], &[]);
        assert!(recovered.chunks_exact(4).any(is_outline));
        for entity in [left, right, neighbor] {
            assert_eq!(
                app.world()
                    .get::<MeshMaterial3d<StandardMaterial>>(entity)
                    .unwrap()
                    .0,
                original
            );
        }
        println!(
            "nearer contributor {samples:?}: both outlines suppressed, both tint pixels verified, all three original materials recovered"
        );
    }
}

fn set_mesh_local_depth(world: &mut World, entity: Entity, z: f32) {
    let id = world.get::<Mesh3d>(entity).unwrap().0.id();
    let mut meshes = world.resource_mut::<Assets<Mesh>>();
    let mut mesh = meshes.get_mut(id).unwrap();
    let Some(VertexAttributeValues::Float32x3(positions)) =
        mesh.attribute_mut(Mesh::ATTRIBUTE_POSITION)
    else {
        panic!("rear control requires explicit mesh positions");
    };
    for position in positions {
        position[2] = z;
    }
}

fn check_close_depth(
    app: &mut App,
    camera: Entity,
    front_plates: [Entity; 2],
    rear: Entity,
    projection: &str,
    separations: [f32; 3],
) {
    select(app, &[]);
    for entity in front_plates {
        app.world_mut()
            .entity_mut(entity)
            .insert(Visibility::Hidden);
    }
    app.world_mut()
        .entity_mut(camera)
        .insert((Transform::from_xyz(0.0, 0.0, 5.0), Msaa::Sample4));
    app.world_mut()
        .get_mut::<Transform>(rear)
        .unwrap()
        .translation
        .z = -0.1;
    app.update();
    let positive_point = project(app.world(), camera, Vec3::new(0.60, -0.75, -0.1));
    let positive = capture_matching(app, &[], &[], |pixels| {
        let red = pixel(pixels, positive_point.x as u32, positive_point.y as u32);
        red[0] > 170 && red[1] < 100
    });
    let red = pixel(&positive, positive_point.x as u32, positive_point.y as u32);
    println!("{projection} visible rear color control: {red:?}");
    for entity in front_plates {
        app.world_mut()
            .entity_mut(entity)
            .insert(Visibility::Inherited);
    }
    for distance in [5.0, 10.0] {
        app.world_mut()
            .entity_mut(camera)
            .insert(Transform::from_xyz(0.0, 0.0, distance));
        for separation in separations {
            app.world_mut()
                .get_mut::<Transform>(rear)
                .unwrap()
                .translation
                .z = -separation;
            for samples in [Msaa::Sample4, Msaa::Off] {
                app.world_mut().entity_mut(camera).insert(samples);
                select(app, &[]);
                app.update();
                let center_world = Vec3::new(0.60, -0.75, -separation);
                let center = project(app.world(), camera, center_world);
                let edge = project(app.world(), camera, Vec3::new(0.5, -0.75, -separation));
                let context = format!(
                    "{projection}, separation={separation}, distance={distance}, {samples:?}"
                );
                let ordinary = capture_matching(app, &[], &[], |pixels| {
                    let center = pixel(pixels, center.x as u32, center.y as u32);
                    center[..3].iter().all(|value| (65..=90).contains(value))
                });
                let ordinary_pixel = pixel(&ordinary, center.x as u32, center.y as u32);
                let world = app.world();
                let view = world.get::<Camera>(camera).unwrap();
                let transform = world.get::<GlobalTransform>(camera).unwrap();
                let front_depth = view
                    .world_to_ndc(transform, Vec3::new(0.60, -0.75, 0.0))
                    .unwrap()
                    .z;
                let rear_depth = view.world_to_ndc(transform, center_world).unwrap().z;
                assert!(
                    front_depth > rear_depth,
                    "expected distinct projected depths; {context}"
                );
                let depth_steps = front_depth.to_bits() - rear_depth.to_bits();
                select(app, &[OCCLUDED]);
                let selected = capture(app, &[OCCLUDED], &[]);
                assert!(
                    !outline_near(&selected, edge.x as u32, edge.y as u32),
                    "genuinely separated hidden edge leaked; {context}"
                );
                let stroke_pixels = selected
                    .chunks_exact(4)
                    .filter(|pixel| is_outline(pixel))
                    .count();
                assert_eq!(
                    stroke_pixels, 0,
                    "fully occluded group produced an outline; {context}"
                );
                println!(
                    "close depth {context}: projected depth steps={depth_steps}, ordinary center={ordinary_pixel:?}, outline pixels={stroke_pixels}"
                );
            }
        }
    }
}

fn project(world: &World, camera: Entity, point: Vec3) -> Vec2 {
    world
        .get::<Camera>(camera)
        .unwrap()
        .world_to_viewport(world.get::<GlobalTransform>(camera).unwrap(), point)
        .unwrap()
}

fn plate(
    world: &mut World,
    group: Entity,
    material: &Handle<StandardMaterial>,
    center: Vec2,
    size: Vec2,
) -> Entity {
    let mesh = world
        .resource_mut::<Assets<Mesh>>()
        .add(Rectangle::new(size.x, size.y));
    world
        .spawn((
            Mesh3d(mesh),
            MeshMaterial3d(material.clone()),
            Transform::from_translation(center.extend(0.0)),
            ChildOf(group),
        ))
        .id()
}

fn select(app: &mut App, paths: &[&str]) {
    let targets: Vec<_> = paths
        .iter()
        .map(|&path| SceneAnchor::active_session(path))
        .collect();
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            primary: targets.first().cloned(),
            targets,
        })
        .expect("replace explicit selection");
}

fn capture(app: &mut App, expected_ready: &[&str], expected_unavailable: &[&str]) -> Vec<u8> {
    capture_matching(app, expected_ready, expected_unavailable, |_| true)
}

fn capture_matching(
    app: &mut App,
    expected_ready: &[&str],
    expected_unavailable: &[&str],
    pixels_match: impl Fn(&[u8]) -> bool,
) -> Vec<u8> {
    let mut consecutive = 0;
    let mut previous = app.world().resource::<OutlineFrame>().sequence;
    for _ in 0..180 {
        app.update();
        let fallback = app.world().resource::<SelectionBoundaryFallback>();
        let frame = app.world().resource::<OutlineFrame>();
        if expected_ready.iter().all(|&path| {
            fallback
                .coverage
                .accepts(&SceneAnchor::active_session(path))
        }) && expected_unavailable.iter().all(|&path| {
            !fallback
                .coverage
                .accepts(&SceneAnchor::active_session(path))
        }) && frame.pixels.len() == (SIZE * SIZE * 4) as usize
            && pixels_match(&frame.pixels)
        {
            if frame.sequence != previous {
                consecutive += 1;
            }
            if consecutive == 8 {
                return frame.pixels.clone();
            }
        } else {
            consecutive = 0;
        }
        previous = frame.sequence;
        thread::sleep(Duration::from_millis(4));
    }
    let fallback = app.world().resource::<SelectionBoundaryFallback>();
    panic!(
        "expected ready {expected_ready:?} and unavailable {expected_unavailable:?}, got {fallback:?}"
    );
}

fn pixel(bytes: &[u8], x: u32, y: u32) -> &[u8] {
    let offset = ((y * SIZE + x) * 4) as usize;
    &bytes[offset..offset + 4]
}

fn is_outline(pixel: &[u8]) -> bool {
    pixel[0] > 205 && pixel[1] > 155 && pixel[2] < 125
}

fn outline_near(bytes: &[u8], x: u32, y: u32) -> bool {
    (y - 3..=y + 3).any(|row| (x - 3..=x + 3).any(|column| is_outline(pixel(bytes, column, row))))
}
