use super::super::source::{CapMaterialProps, Occurrence};
use super::super::topology::{qualify_mesh, qualify_triangles};
use super::*;
use std::path::Path;
use std::sync::Arc;

fn default_material_props() -> CapMaterialProps {
    CapMaterialProps {
        base_color: Vec4::ONE,
        emissive: Vec4::ZERO,
        reflectance: Vec3::splat(0.5),
        perceptual_roughness: 0.5,
        metallic: 0.0,
        flags: 0,
    }
}

fn load_fixture_geometry(prim_path: &str) -> Arc<ClosedGeometry> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/section_caps/solid_hollow_and_invalid.usda");
    let stage = openusd::usd::Stage::open(fixture.to_str().expect("utf8 fixture path"))
        .expect("open section caps fixture");
    let path = openusd::sdf::Path::new(prim_path).expect("valid prim path");
    let read = usd_bevy::read::geom::read_mesh(&stage, &path)
        .expect("read mesh")
        .expect("mesh present");
    let mesh = usd_bevy::mesh::mesh_from_usd(&read);
    Arc::new(qualify_mesh(&mesh).expect("fixture mesh should qualify"))
}

fn cube_triangles(half: f32) -> Vec<[f32; 3]> {
    let p = [
        [-half, -half, -half],
        [half, -half, -half],
        [half, half, -half],
        [-half, half, -half],
        [-half, -half, half],
        [half, -half, half],
        [half, half, half],
        [-half, half, half],
    ];
    let idx: [usize; 36] = [
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 1, 2, 6, 1, 6, 5, 2, 3, 7, 2, 7, 6,
        3, 0, 4, 3, 4, 7,
    ];
    idx.into_iter().map(|i| p[i]).collect()
}

fn make_occurrence(
    entity: Entity,
    pick_entity: Entity,
    geometry: Arc<ClosedGeometry>,
    world_from_local: Mat4,
    planes: Vec<Vec4>,
    cap_planes: Vec<Vec4>,
) -> Occurrence {
    Occurrence {
        entity,
        pick_entity,
        geometry_id: 1,
        geometry,
        world_from_local,
        planes,
        cap_planes,
        material: default_material_props(),
    }
}

#[test]
fn solid_cap_ray_hits_with_outward_normal_including_backface_diagonal() {
    let entity = Entity::from_bits(11);
    let geometry = load_fixture_geometry("/Caps/Solid");
    // Keep z <= 0: inward normal (0, 0, -1), outward cap normal (0, 0, +1).
    let plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            Mat4::IDENTITY,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    // Ray passes directly through the shared diagonal edge on the z = -1 back face.
    let front_ray = Ray3d::new(Vec3::new(0.0, 0.0, 5.0), Dir3::NEG_Z);
    let hit = pick_section_caps_matching(&candidates, front_ray, |_| true)
        .expect("front-facing solid cap must be hit");
    assert_eq!(hit.pick_entity, entity);
    assert!(
        (hit.distance - 5.0).abs() < 1.0e-4,
        "distance={}",
        hit.distance
    );
    assert!(hit.world_point.distance(Vec3::ZERO) < 1.0e-4);
    assert!(
        hit.normal.distance(Vec3::Z) < 1.0e-4,
        "normal={:?}",
        hit.normal
    );

    // Ray entering from behind the cut plane must not hit the back-facing cap.
    let back_ray = Ray3d::new(Vec3::new(0.0, 0.0, -5.0), Dir3::Z);
    assert!(pick_section_caps_matching(&candidates, back_ray, |_| true).is_none());
}

#[test]
fn hollow_tube_cap_hits_wall_and_passes_straight_through_center_void() {
    let entity = Entity::from_bits(22);
    let geometry = load_fixture_geometry("/Caps/Hollow");
    let plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            Mat4::IDENTITY,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    let wall_ray = Ray3d::new(Vec3::new(0.75, 0.0, 4.0), Dir3::NEG_Z);
    let wall_hit = pick_section_caps_matching(&candidates, wall_ray, |_| true)
        .expect("ray through hollow tube wall must hit solid cap");
    assert_eq!(wall_hit.pick_entity, entity);
    assert!((wall_hit.distance - 4.0).abs() < 1.0e-4);
    assert!(wall_hit.normal.distance(Vec3::Z) < 1.0e-4);

    let void_ray = Ray3d::new(Vec3::new(0.0, 0.0, 4.0), Dir3::NEG_Z);
    assert!(
        pick_section_caps_matching(&candidates, void_ray, |_| true).is_none(),
        "ray through hollow tube central void must pass through"
    );

    let outside_ray = Ray3d::new(Vec3::new(1.5, 0.0, 4.0), Dir3::NEG_Z);
    assert!(pick_section_caps_matching(&candidates, outside_ray, |_| true).is_none());
}

#[test]
fn nested_opposite_sign_cavity_passes_rays_through_inner_void_and_hits_wall() {
    let entity = Entity::from_bits(33);
    let mut vertices = cube_triangles(2.0);
    let mut inner = cube_triangles(1.0);
    for tri in inner.chunks_exact_mut(3) {
        tri.swap(0, 1);
    }
    vertices.extend(inner);
    let geometry = Arc::new(qualify_triangles(vertices).expect("nested cavity should qualify"));
    let plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            Mat4::IDENTITY,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    let wall_ray = Ray3d::new(Vec3::new(1.5, 0.0, 5.0), Dir3::NEG_Z);
    assert!(pick_section_caps_matching(&candidates, wall_ray, |_| true).is_some());

    let cavity_ray = Ray3d::new(Vec3::new(0.0, 0.0, 5.0), Dir3::NEG_Z);
    assert!(
        pick_section_caps_matching(&candidates, cavity_ray, |_| true).is_none(),
        "ray through nested opposite-sign cavity must pass straight through"
    );
}

#[test]
fn reflected_negative_determinant_solid_cap_is_pickable() {
    let entity = Entity::from_bits(44);
    let geometry = load_fixture_geometry("/Caps/Reflected");
    let plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let reflected = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            reflected,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    let ray = Ray3d::new(Vec3::new(0.25, -0.25, 6.0), Dir3::NEG_Z);
    let hit = pick_section_caps_matching(&candidates, ray, |_| true)
        .expect("reflected solid cap must remain pickable");
    assert_eq!(hit.pick_entity, entity);
    assert!((hit.distance - 6.0).abs() < 1.0e-4);
    assert!(hit.normal.distance(Vec3::Z) < 1.0e-4);
}

#[test]
fn overlapping_solids_and_admit_predicate_resolve_nearest_admitted_cap() {
    let near_entity = Entity::from_bits(55);
    let far_entity = Entity::from_bits(66);
    let geometry = Arc::new(qualify_triangles(cube_triangles(1.0)).expect("cube"));
    // Near cap at z = 0.5 (keep z <= 0.5 => -z + 0.5 >= 0).
    let near_plane = Vec4::new(0.0, 0.0, -1.0, 0.5);
    // Far cap at z = 0.0 (keep z <= 0.0 => -z >= 0).
    let far_plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![
            make_occurrence(
                far_entity,
                far_entity,
                geometry.clone(),
                Mat4::IDENTITY,
                vec![far_plane],
                vec![far_plane],
            ),
            make_occurrence(
                near_entity,
                near_entity,
                geometry,
                Mat4::IDENTITY,
                vec![near_plane],
                vec![near_plane],
            ),
        ],
        revision: 1,
    };

    let ray = Ray3d::new(Vec3::new(0.0, 0.0, 5.0), Dir3::NEG_Z);
    let nearest = pick_section_caps_matching(&candidates, ray, |_| true).expect("hit");
    assert_eq!(nearest.pick_entity, near_entity);
    assert!((nearest.distance - 4.5).abs() < 1.0e-4);

    let filtered =
        pick_section_caps_matching(&candidates, ray, |entity| entity != near_entity).expect("hit");
    assert_eq!(filtered.pick_entity, far_entity);
    assert!((filtered.distance - 5.0).abs() < 1.0e-4);
}

#[test]
fn multi_plane_clip_trims_cap_picking_to_kept_volume_intersection() {
    let entity = Entity::from_bits(77);
    let geometry = Arc::new(qualify_triangles(cube_triangles(1.0)).expect("cube"));
    let cut_z = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let keep_pos_x = Vec4::new(1.0, 0.0, 0.0, 0.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            Mat4::IDENTITY,
            vec![cut_z, keep_pos_x],
            vec![cut_z],
        )],
        revision: 1,
    };

    let inside_ray = Ray3d::new(Vec3::new(0.5, 0.0, 5.0), Dir3::NEG_Z);
    assert!(pick_section_caps_matching(&candidates, inside_ray, |_| true).is_some());

    let trimmed_ray = Ray3d::new(Vec3::new(-0.5, 0.0, 5.0), Dir3::NEG_Z);
    assert!(pick_section_caps_matching(&candidates, trimmed_ray, |_| true).is_none());
}

#[test]
fn close_zoom_ray_origin_inside_mesh_aabb_picks_solid_cap_face() {
    let entity = Entity::from_bits(88);
    let geometry = Arc::new(qualify_triangles(cube_triangles(1.0)).expect("cube"));
    // Keep z <= 0 on [-1, 1]^3; camera ray originates strictly inside the mesh AABB at z = 0.4.
    let plane = Vec4::new(0.0, 0.0, -1.0, 0.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            Mat4::IDENTITY,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    let close_ray = Ray3d::new(Vec3::new(0.0, 0.0, 0.4), Dir3::NEG_Z);
    let hit = pick_section_caps_matching(&candidates, close_ray, |_| true)
        .expect("close-zoom ray originating inside mesh AABB must pick cap face");
    assert_eq!(hit.pick_entity, entity);
    assert!(
        (hit.distance - 0.4).abs() < 1.0e-4,
        "distance={}",
        hit.distance
    );
    assert!(hit.world_point.distance(Vec3::ZERO) < 1.0e-4);
    assert!(hit.normal.distance(Vec3::Z) < 1.0e-4);
}

#[test]
fn rotated_solid_and_oblique_cut_plane_pick_exact_cap_point_and_normal() {
    let entity = Entity::from_bits(99);
    let geometry = Arc::new(qualify_triangles(cube_triangles(1.0)).expect("cube"));
    let rotation = Quat::from_euler(EulerRot::YXZ, 0.65, -0.4, 0.25);
    let world_from_local = Mat4::from_rotation_translation(rotation, Vec3::new(2.0, -1.0, 0.5));
    // Oblique cut plane passing through the rotated cube center with inward normal along (-1, -1, -2).
    let inward = Vec3::new(-1.0, -1.0, -2.0).normalize();
    let center = Vec3::new(2.0, -1.0, 0.5);
    let plane = Vec4::new(inward.x, inward.y, inward.z, -inward.dot(center));
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            world_from_local,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    let ray_origin = center - inward * 3.0;
    let ray_dir = Dir3::new(inward).expect("unit ray direction");
    let hit = pick_section_caps_matching(&candidates, Ray3d::new(ray_origin, ray_dir), |_| true)
        .expect("rotated solid oblique cut plane must be picked");
    assert_eq!(hit.pick_entity, entity);
    assert!(
        (hit.distance - 3.0).abs() < 1.0e-4,
        "distance={}",
        hit.distance
    );
    assert!(hit.world_point.distance(center) < 1.0e-4);
    assert!(hit.normal.distance(-inward) < 1.0e-4);
}

#[test]
fn seam_welded_hollow_cavity_preserves_void_and_picks_solid_cap_ring() {
    let entity = Entity::from_bits(101);
    let mut outer = cube_triangles(2.0);
    // Inject near-zero seam dust on the -Z face (triangles 0..2) so bit-exact welding splits edges.
    for vertex in &mut outer[..6] {
        if vertex[0] == -2.0 {
            vertex[0] = -2.0 + 4.0e-7_f32;
        }
    }
    // Shift outer cube by +2 along Z so one face lies on z = 0 with -4.034e-24 near-zero dust.
    for vertex in &mut outer {
        vertex[2] += 2.0;
    }
    for vertex in &mut outer[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }

    let mut inner = cube_triangles(1.0);
    for tri in inner.chunks_exact_mut(3) {
        tri.swap(0, 1);
    }
    for vertex in &mut inner {
        vertex[2] += 2.0;
    }
    // Perturb one inner cavity face by sub-weld_eps noise (5e-7 <= weld_eps = 4e-6).
    for vertex in &mut inner[..6] {
        vertex[2] -= 5.0e-7_f32;
    }

    let mut vertices = outer;
    vertices.extend(inner);
    let geometry = Arc::new(
        qualify_triangles(vertices)
            .expect("hollow cavity mesh with near-zero and sub-eps seam dust must qualify"),
    );

    // Cut through z = 2.0 (keep z <= 2.0 => inward normal (0, 0, -1), w = +2.0).
    let plane = Vec4::new(0.0, 0.0, -1.0, 2.0);
    let candidates = CapCandidates {
        camera: None,
        occurrences: vec![make_occurrence(
            entity,
            entity,
            geometry,
            Mat4::IDENTITY,
            vec![plane],
            vec![plane],
        )],
        revision: 1,
    };

    let solid_ring_ray = Ray3d::new(Vec3::new(1.5, 0.0, 6.0), Dir3::NEG_Z);
    let hit = pick_section_caps_matching(&candidates, solid_ring_ray, |_| true)
        .expect("ray through seam-welded hollow cap ring must hit solid wall");
    assert_eq!(hit.pick_entity, entity);
    assert!(
        (hit.distance - 4.0).abs() < 1.0e-4,
        "unexpected cap hit distance: {}",
        hit.distance
    );
    assert!(hit.normal.distance(Vec3::Z) < 1.0e-4);

    let borehole_ray = Ray3d::new(Vec3::new(0.0, 0.0, 6.0), Dir3::NEG_Z);
    assert!(
        pick_section_caps_matching(&candidates, borehole_ray, |_| true).is_none(),
        "ray through central borehole of seam-welded hollow mesh must pass straight through"
    );
}
