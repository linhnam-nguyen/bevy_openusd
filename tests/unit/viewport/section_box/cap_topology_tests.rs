use super::*;
use bevy::asset::RenderAssetUsages;
use std::path::Path;

fn box_triangles(min: [f32; 3], max: [f32; 3]) -> Vec<[f32; 3]> {
    let [x0, y0, z0] = min;
    let [x1, y1, z1] = max;
    let p = [
        [x0, y0, z0],
        [x1, y0, z0],
        [x1, y1, z0],
        [x0, y1, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x1, y1, z1],
        [x0, y1, z1],
    ];
    let idx: [usize; 36] = [
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 1, 2, 6, 1, 6, 5, 2, 3, 7, 2, 7, 6,
        0, 4, 7, 0, 7, 3,
    ];
    idx.into_iter().map(|i| p[i]).collect()
}

fn has_exact_open_edge(vertices: &[[f32; 3]]) -> bool {
    let mut ids = HashMap::<[u32; 3], usize>::new();
    let mut edges = HashMap::<(usize, usize), u32>::new();
    for face in vertices.chunks_exact(3) {
        let mut tri = [0usize; 3];
        for (slot, &vertex) in tri.iter_mut().zip(face.iter()) {
            let key = vertex.map(|c| if c == 0.0 { 0 } else { c.to_bits() });
            let next = ids.len();
            *slot = *ids.entry(key).or_insert(next);
        }
        for i in 0..3 {
            let (a, b) = (tri[i], tri[(i + 1) % 3]);
            let key = if a < b { (a, b) } else { (b, a) };
            *edges.entry(key).or_default() += 1;
        }
    }
    edges.values().any(|&count| count != 2)
}

fn translate_vertices(vertices: &[[f32; 3]], offset: [f32; 3]) -> Vec<[f32; 3]> {
    vertices
        .iter()
        .map(|p| [p[0] + offset[0], p[1] + offset[1], p[2] + offset[2]])
        .collect()
}

fn tetrahedron(offset: [f32; 3]) -> Vec<[f32; 3]> {
    let vertices = [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    [0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3]
        .into_iter()
        .map(|i| {
            let p = vertices[i];
            [p[0] + offset[0], p[1] + offset[1], p[2] + offset[2]]
        })
        .collect()
}

fn uv_sphere_triangles(segments: usize, rings: usize, radius: f32) -> Vec<[f32; 3]> {
    use std::f32::consts::PI;

    let mut points = Vec::new();
    points.push([0.0, radius, 0.0]);
    for ring in 1..rings {
        let phi = PI * ring as f32 / rings as f32;
        let y = radius * phi.cos();
        let sin_phi = radius * phi.sin();
        for seg in 0..segments {
            let theta = 2.0 * PI * seg as f32 / segments as f32;
            points.push([sin_phi * theta.cos(), y, sin_phi * theta.sin()]);
        }
    }
    let south_pole = points.len();
    points.push([0.0, -radius, 0.0]);

    let mut triangles = Vec::new();
    for seg in 0..segments {
        let next = (seg + 1) % segments;
        let a = 1 + seg;
        let b = 1 + next;
        triangles.extend([points[0], points[b], points[a]]);
    }
    for ring in 0..(rings - 2) {
        let row = 1 + ring * segments;
        let next_row = row + segments;
        for seg in 0..segments {
            let next = (seg + 1) % segments;
            let a = row + seg;
            let b = row + next;
            let c = next_row + seg;
            let d = next_row + next;
            triangles.extend([points[a], points[b], points[d]]);
            triangles.extend([points[a], points[d], points[c]]);
        }
    }
    let last_row = 1 + (rings - 2) * segments;
    for seg in 0..segments {
        let next = (seg + 1) % segments;
        let a = last_row + seg;
        let b = last_row + next;
        triangles.extend([points[a], points[b], points[south_pole]]);
    }
    triangles
}

#[test]
fn exact_weld_admits_closed_shell_and_rejects_open_or_nonmanifold_shells() {
    let solid = tetrahedron([0.; 3]);
    assert!(qualify_triangles(solid.clone()).is_some());
    let mut open = solid.clone();
    open.truncate(9);
    assert!(qualify_triangles(open).is_none());
    let mut duplicate = solid.clone();
    duplicate.extend_from_slice(&solid[..3]);
    assert!(qualify_triangles(duplicate).is_none());
    let mut inconsistent = solid.clone();
    inconsistent.swap(0, 1);
    assert!(qualify_triangles(inconsistent).is_none());
    let mut pinched = solid.clone();
    pinched.extend(tetrahedron([1., 0., 0.]));
    assert!(qualify_triangles(pinched).is_none());
}

#[test]
fn reversed_winding_remains_a_closed_shell() {
    let mut reflected = tetrahedron([0.; 3]);
    for p in &mut reflected {
        p[0] = -p[0];
    }
    assert!(qualify_triangles(reflected).is_some());
}

#[test]
fn high_triangle_count_closed_solid_above_255_triangles_is_admitted() {
    // 24 segments * 16 rings = 24 * 2 + 24 * 14 * 2 = 720 triangles.
    let sphere = uv_sphere_triangles(24, 16, 1.5);
    assert_eq!(sphere.len() / 3, 720);
    let qualified = qualify_triangles(sphere);
    assert!(
        qualified.is_some(),
        "720-triangle closed manifold solid must qualify for section capping"
    );
}

#[test]
fn disjoint_same_sign_multi_shell_solid_is_admitted_and_mixed_sign_rejected() {
    let mut vertices = Vec::new();
    for i in 0..64 {
        vertices.extend(tetrahedron([2.0 * i as f32, 0., 0.]));
    }
    assert!(
        qualify_triangles(vertices).is_some(),
        "disjoint same-sign closed solid shells must qualify"
    );

    let mut mixed = tetrahedron([0., 0., 0.]);
    let mut flipped = tetrahedron([3., 0., 0.]);
    for tri in flipped.chunks_exact_mut(3) {
        tri.swap(0, 1);
    }
    mixed.extend(flipped);
    assert!(
        qualify_triangles(mixed).is_none(),
        "disjoint shells with opposite winding signs must be rejected"
    );
}

#[test]
fn nested_opposite_sign_cavity_admitted_while_same_sign_nested_rejected() {
    let mut outer = tetrahedron([0.; 3]);
    for p in &mut outer {
        for v in p {
            *v *= 4.0;
        }
    }
    let inner = tetrahedron([0.5; 3]);
    let mut same_sign = outer.clone();
    same_sign.extend(inner.iter().copied());
    assert!(
        qualify_triangles(same_sign).is_none(),
        "same-sign nested shells must be rejected"
    );

    let mut reversed_inner = inner;
    for triangle in reversed_inner.chunks_exact_mut(3) {
        triangle.swap(0, 1);
    }
    outer.extend(reversed_inner);
    assert!(
        qualify_triangles(outer).is_some(),
        "cleanly nested opposite-sign cavity shell must be admitted"
    );
}

#[test]
fn combined_multi_material_subset_halves_qualify_when_merged() {
    let full = tetrahedron([0.; 3]);
    let subset_a = full[..6].to_vec();
    let subset_b = full[6..].to_vec();
    assert!(qualify_triangles(subset_a.clone()).is_none());
    assert!(qualify_triangles(subset_b.clone()).is_none());
    let mut combined = subset_a;
    combined.extend(subset_b);
    assert!(
        qualify_triangles(combined).is_some(),
        "combined subset triangles forming a closed solid must qualify"
    );
}

#[test]
fn zero_volume_sheet_and_self_intersecting_shells_are_rejected() {
    let mut flat = tetrahedron([0.; 3]);
    for p in &mut flat {
        p[2] = 0.0;
    }
    assert!(
        qualify_triangles(flat).is_none(),
        "zero-volume flattened shell must be rejected"
    );

    let mut overlapping = tetrahedron([0., 0., 0.]);
    overlapping.extend(tetrahedron([0.25, 0.25, 0.25]));
    assert!(
        qualify_triangles(overlapping).is_none(),
        "overlapping intersecting shells must be rejected"
    );
}

#[test]
fn section_caps_fixture_qualifies_five_valid_solids_and_rejects_two_invalid() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/section_caps/solid_hollow_and_invalid.usda");
    let stage = openusd::usd::Stage::open(fixture.to_str().expect("utf8 fixture path"))
        .expect("open section caps fixture");

    let expected = [
        ("/Caps/Solid", true),
        ("/Caps/Hollow", true),
        ("/Caps/Reflected", true),
        ("/Caps/OverlapA", true),
        ("/Caps/OverlapB", true),
        ("/Caps/Open", false),
        ("/Caps/Nonmanifold", false),
    ];
    for (prim_path, should_qualify) in expected {
        let path = openusd::sdf::Path::new(prim_path).expect("valid prim path");
        let read = usd_bevy::read::geom::read_mesh(&stage, &path)
            .expect("read mesh")
            .expect("mesh present");
        let mesh = usd_bevy::mesh::mesh_from_usd(&read);
        let qualified = qualify_mesh(&mesh).is_some();
        assert_eq!(
            qualified, should_qualify,
            "unexpected topology qualification for {prim_path}"
        );
    }
}

#[test]
fn geometric_crossing_and_coplanar_overlap_do_not_pass_separation() {
    let a = [[0., 0., 0.], [2., 0., 0.], [0., 2., 0.]];
    for b in [
        [[0.5, 0.5, -1.], [0.5, 0.5, 1.], [1., 0.5, 0.]],
        [[0., 0., 0.], [2., 0., 0.], [0.5, 0.5, 0.]],
    ] {
        let triangles = [a, b].concat();
        assert!(super::super::embedded::build_embedded_bvh(&triangles).is_none());
    }
    let valid = [a, [[0., 0., 0.], [2., 0., 0.], [0.5, -1., 0.]]].concat();
    assert!(super::super::embedded::build_embedded_bvh(&valid).is_some());
}

#[test]
fn seam_weld_admits_near_zero_dust_and_sub_eps_noise_without_mutating_mesh() {
    // Wall-like solid box with near-zero IEEE-754 seam dust on adjacent faces.
    let mut wall = box_triangles([0.0, 0.0, 0.0], [4.0, 3.0, 0.2]);
    for vertex in &mut wall[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }
    for vertex in &mut wall[12..18] {
        if vertex[1] == 0.0 {
            vertex[1] = -2.017e-24_f32;
        }
    }
    assert!(
        has_exact_open_edge(&wall),
        "dust-perturbed wall fixture must split edges under bit-exact welding"
    );

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, wall.clone());
    let bits_before: Vec<[u32; 3]> = mesh
        .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .expect("position attribute lookup")
        .expect("position attribute present")
        .as_float3()
        .expect("float3 positions")
        .iter()
        .map(|p| [p[0].to_bits(), p[1].to_bits(), p[2].to_bits()])
        .collect();

    assert!(
        qualify_mesh(&mesh).is_some(),
        "near-zero face-split dust must qualify via bounded seam welding"
    );
    let bits_after: Vec<[u32; 3]> = mesh
        .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .expect("position attribute lookup")
        .expect("position attribute present")
        .as_float3()
        .expect("float3 positions")
        .iter()
        .map(|p| [p[0].to_bits(), p[1].to_bits(), p[2].to_bits()])
        .collect();
    assert_eq!(
        bits_after, bits_before,
        "qualify_mesh must leave source Mesh positions bit-for-bit unchanged"
    );

    // Sub-weld_eps (5e-7 <= 1e-6) seam noise on a 1 m cube must also qualify.
    let mut noisy_cube = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    for vertex in &mut noisy_cube[..6] {
        vertex[2] += 5.0e-7_f32;
    }
    assert!(
        has_exact_open_edge(&noisy_cube),
        "sub-eps perturbed cube must split edges under bit-exact welding"
    );
    assert!(
        qualify_triangles(noisy_cube).is_some(),
        "sub-weld_eps seam noise must qualify cleanly"
    );

    // Hollow opposite-sign cavity mesh carrying both near-zero dust and sub-eps seam noise.
    let mut outer = box_triangles([0.0, 0.0, 0.0], [4.0, 4.0, 4.0]);
    for vertex in &mut outer[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }
    let mut inner = box_triangles([1.0, 1.0, 1.0], [3.0, 3.0, 3.0]);
    for tri in inner.chunks_exact_mut(3) {
        tri.swap(0, 1);
    }
    for vertex in &mut inner[..6] {
        vertex[2] -= 5.0e-7_f32;
    }
    let mut hollow = outer;
    hollow.extend(inner);
    assert!(
        has_exact_open_edge(&hollow),
        "hollow dust fixture must split edges under bit-exact welding"
    );
    assert!(
        qualify_triangles(hollow).is_some(),
        "hollow opposite-sign cavity mesh with seam dust must qualify"
    );
}

#[test]
fn seam_weld_is_translation_invariant_for_narrow_gaps_and_large_coordinates() {
    // 1 m cube with a deliberately narrow real seam gap of 0.25 mm (2.5e-4 m >> weld_eps = 1e-6 m).
    let mut gapped = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    for vertex in &mut gapped[18..24] {
        vertex[0] += 2.5e-4_f32;
    }
    assert!(
        qualify_triangles(gapped.clone()).is_none(),
        "0.25 mm real seam gap must be rejected at the origin"
    );

    let shifted_offset = [1000.0_f32, -500.0_f32, 250.0_f32];
    let shifted_gapped = translate_vertices(&gapped, shifted_offset);
    let gap_after_shift =
        (f64::from(shifted_gapped[18][0]) - f64::from(shifted_gapped[2][0])).abs();
    assert!(
        gap_after_shift > 2.0e-4,
        "0.25 mm gap must remain faithfully represented in f32 after translation: {gap_after_shift}"
    );
    assert!(
        qualify_triangles(shifted_gapped).is_none(),
        "0.25 mm real seam gap must remain rejected at large coordinates without origin inflation"
    );

    // Watertight 1 m cube at large X/Y coordinates (1000, -500, 0) carrying near-zero & sub-eps dust on z = 0.
    let mut shifted_dust = translate_vertices(
        &box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
        [1000.0, -500.0, 0.0],
    );
    for vertex in &mut shifted_dust[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }
    for vertex in &mut shifted_dust[12..18] {
        if vertex[2] == 0.0 {
            vertex[2] = 5.0e-7_f32;
        }
    }
    assert!(
        has_exact_open_edge(&shifted_dust),
        "shifted dust cube must split edges under bit-exact welding"
    );
    assert!(
        qualify_triangles(shifted_dust).is_some(),
        "watertight large-coordinate cube with sub-weld_eps seam dust must qualify"
    );

    // Watertight 10 m cube (weld_eps = 1e-5) translated to (100, -50, 25) with 1-ULP seam noise on z = 25.
    let mut shifted_10m = translate_vertices(
        &box_triangles([0.0, 0.0, 0.0], [10.0, 10.0, 10.0]),
        [100.0, -50.0, 25.0],
    );
    let bumped_z = f32::from_bits(25.0_f32.to_bits() + 1);
    assert!(
        (f64::from(bumped_z) - 25.0_f64).abs() <= 1.0e-5,
        "1 ULP at z = 25.0 must stay within 10 m weld_eps"
    );
    for vertex in &mut shifted_10m[..6] {
        if vertex[2] == 25.0 {
            vertex[2] = bumped_z;
        }
    }
    assert!(
        has_exact_open_edge(&shifted_10m),
        "10 m shifted cube must split edges under bit-exact welding"
    );
    assert!(
        qualify_triangles(shifted_10m).is_some(),
        "watertight 10 m large-coordinate cube with 1-ULP seam noise must qualify"
    );

    // Clean watertight 1 m cube translated to (1000, -500, 250) qualifies directly.
    let shifted_clean = translate_vertices(
        &box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
        shifted_offset,
    );
    assert!(
        qualify_triangles(shifted_clean).is_some(),
        "clean translated large-coordinate cube must qualify"
    );
}

#[test]
fn seam_weld_rejects_genuine_defects_and_anti_chaining_gap_bridge() {
    // Missing-face open cube with near-zero dust remains rejected.
    let mut open = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    for vertex in &mut open[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }
    open.truncate(30);
    assert!(
        qualify_triangles(open).is_none(),
        "genuine open cube with missing face must remain rejected"
    );

    // Non-manifold T-fin (edge count == 3) remains rejected even with seam dust.
    let mut t_fin = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    for vertex in &mut t_fin[..6] {
        if vertex[2] == 0.0 {
            vertex[2] = -4.034e-24_f32;
        }
    }
    t_fin.extend([[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.5, -1.0, 0.0]]);
    assert!(
        qualify_triangles(t_fin).is_none(),
        "non-manifold T-fin must remain rejected"
    );

    // Zero-volume flattened sheet remains rejected even with seam dust.
    let mut sheet = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    for vertex in &mut sheet {
        vertex[2] = 0.0;
    }
    sheet[0][2] = -4.034e-24_f32;
    assert!(
        qualify_triangles(sheet).is_none(),
        "zero-volume flattened sheet must remain rejected"
    );

    // Anti-chaining test: 6 triangles share corner (0, 0, 0) on a 1 m cube (weld_eps = 1e-6).
    // Perturb those 6 copies into a 0.6e-6 step chain spanning 3.0e-6 (> 2.0 * weld_eps).
    // Transitive chaining would falsely weld all 6; fixed-representative clustering must reject.
    let mut chained_reject = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    let mut step = 0usize;
    for tri in chained_reject.chunks_exact_mut(3) {
        for vertex in tri.iter_mut() {
            if *vertex == [0.0, 0.0, 0.0] {
                vertex[0] = (step as f32) * 0.6e-6_f32;
                step += 1;
            }
        }
    }
    assert_eq!(step, 6, "all 6 corner triangles must share (0, 0, 0)");
    assert!(
        qualify_triangles(chained_reject).is_none(),
        "sub-epsilon vertex chain bridging > 2.0 * weld_eps must be rejected"
    );

    // Control: the same 6-copy corner fan within <= 1.0 * weld_eps (0.15e-6 steps, total 0.75e-6) qualifies.
    let mut bounded_fan = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    let mut control_step = 0usize;
    for tri in bounded_fan.chunks_exact_mut(3) {
        for vertex in tri.iter_mut() {
            if *vertex == [0.0, 0.0, 0.0] {
                vertex[0] = (control_step as f32) * 0.15e-6_f32;
                control_step += 1;
            }
        }
    }
    assert_eq!(control_step, 6);
    assert!(
        has_exact_open_edge(&bounded_fan),
        "bounded corner fan must split edges under bit-exact welding"
    );
    assert!(
        qualify_triangles(bounded_fan).is_some(),
        "corner fan strictly within weld_eps must qualify"
    );

    // Pinched vertex between two closed shells with near-zero dust remains rejected.
    let mut pinched = tetrahedron([0.0, 0.0, 0.0]);
    pinched.extend(tetrahedron([1.0, 0.0, 0.0]));
    pinched[0][2] = -4.034e-24_f32;
    assert!(
        qualify_triangles(pinched).is_none(),
        "pinched vertex between two shells must remain rejected after seam weld fallback"
    );

    // Non-finite vertex coordinates must be rejected before Stage 2 runs.
    let mut non_finite = box_triangles([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    non_finite[0][0] = f32::NAN;
    assert!(
        qualify_triangles(non_finite).is_none(),
        "NaN vertex must be rejected"
    );
}
