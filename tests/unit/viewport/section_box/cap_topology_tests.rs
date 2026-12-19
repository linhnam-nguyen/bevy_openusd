use super::*;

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
fn stencil_wrap_cannot_alias_zero_for_admitted_meshes() {
    let mut vertices = Vec::new();
    for i in 0..64 {
        vertices.extend(tetrahedron([2.0 * i as f32, 0., 0.]));
    }
    assert!(qualify_triangles(vertices).is_none());
}

#[test]
fn disconnected_nested_shells_are_not_solid_authority() {
    let mut outer = tetrahedron([0.; 3]);
    for p in &mut outer {
        for v in p {
            *v *= 4.0;
        }
    }
    let inner = tetrahedron([0.5; 3]);
    let mut nested = outer.clone();
    nested.extend(inner.iter().copied());
    assert!(qualify_triangles(nested).is_none());
    let mut reversed_inner = inner;
    for triangle in reversed_inner.chunks_exact_mut(3) {
        triangle.swap(0, 1);
    }
    outer.extend(reversed_inner);
    assert!(qualify_triangles(outer).is_none());
}

#[test]
fn geometric_crossing_and_coplanar_overlap_do_not_pass_separation() {
    let a = [[0., 0., 0.], [2., 0., 0.], [0., 2., 0.]];
    for b in [
        [[0.5, 0.5, -1.], [0.5, 0.5, 1.], [1., 0.5, 0.]],
        [[0., 0., 0.], [2., 0., 0.], [0.5, 0.5, 0.]],
    ] {
        let triangles = [a, b].concat();
        assert!(!super::super::embedded::embedded_shell(&triangles));
    }
    let valid = [a, [[0., 0., 0.], [2., 0., 0.], [0.5, -1., 0.]]].concat();
    assert!(super::super::embedded::embedded_shell(&valid));
}
