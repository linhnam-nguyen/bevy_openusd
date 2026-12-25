use super::*;

fn quad_mesh() -> Mesh {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ],
    );
    mesh.insert_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]));
    mesh
}

fn split_normal_cube_mesh() -> Mesh {
    let faces: [[[f32; 3]; 4]; 6] = [
        [
            [0.0, 0.0, 1.0],
            [1.0, 0.0, 1.0],
            [1.0, 1.0, 1.0],
            [0.0, 1.0, 1.0],
        ],
        [
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
        ],
        [
            [1.0, 0.0, 1.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [1.0, 1.0, 1.0],
        ],
        [
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 1.0, 1.0],
            [0.0, 1.0, 0.0],
        ],
        [
            [0.0, 1.0, 1.0],
            [1.0, 1.0, 1.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ],
        [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0],
        ],
    ];
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    for (idx, corners) in faces.into_iter().enumerate() {
        let base = (idx * 4) as u32;
        positions.extend_from_slice(&corners);
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

#[test]
fn coplanar_quad_suppresses_internal_diagonal_and_keeps_four_boundaries() {
    let quad = quad_mesh();
    let extracted = extract_feature_edges(&quad, 30).expect("quad produces boundary edges");

    assert_eq!(extracted.segments.len(), 4);
    assert_eq!(extracted.boundary_count, 4);
    assert_eq!(extracted.crease_count, 0);
    assert_eq!(extracted.non_manifold_count, 0);
    assert_eq!(
        extracted.mesh.primitive_topology(),
        PrimitiveTopology::LineList
    );
    assert_eq!(extracted.mesh.indices().unwrap().len(), 8);
}

#[test]
fn split_normal_cube_suppresses_face_diagonals_and_classifies_twelve_creases() {
    let cube = split_normal_cube_mesh();
    let extracted = extract_feature_edges(&cube, 30).expect("cube produces crease edges");

    assert_eq!(extracted.segments.len(), 12);
    assert_eq!(extracted.crease_count, 12);
    assert_eq!(extracted.boundary_count, 0);
    assert_eq!(extracted.non_manifold_count, 0);
}

#[test]
fn crease_angle_controls_hinge_detection_deterministically() {
    let angle = 45.0f32.to_radians();
    let mut hinge = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    hinge.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [-1.0, 0.5, 0.0],
            [angle.cos(), 0.5, angle.sin()],
        ],
    );
    hinge.insert_indices(Indices::U32(vec![0, 1, 2, 1, 0, 3]));

    let strict = extract_feature_edges(&hinge, 30).expect("30 deg detects 45 deg hinge");
    assert_eq!(strict.crease_count, 1);
    assert_eq!(strict.boundary_count, 4);

    let relaxed = extract_feature_edges(&hinge, 60).expect("60 deg suppresses 45 deg hinge");
    assert_eq!(relaxed.crease_count, 0);
    assert_eq!(relaxed.boundary_count, 4);
}

#[test]
fn classifies_non_manifold_edges() {
    let mut fin = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    fin.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 0.5, 0.0],
            [-1.0, 0.5, 0.0],
            [0.0, 0.5, 1.0],
        ],
    );
    fin.insert_indices(Indices::U32(vec![0, 1, 2, 1, 0, 3, 0, 1, 4]));
    let extracted_fin = extract_feature_edges(&fin, 30).expect("fin extracts edges");
    assert_eq!(extracted_fin.non_manifold_count, 1);
}

#[test]
fn rejects_non_triangle_topology_and_non_finite_positions() {
    let points = Mesh::new(PrimitiveTopology::PointList, RenderAssetUsages::MAIN_WORLD);
    assert!(extract_feature_edges(&points, 30).is_none());

    let mut nan_mesh = quad_mesh();
    nan_mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[f32::NAN, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    nan_mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
    assert!(extract_feature_edges(&nan_mesh, 30).is_none());
}

#[test]
fn segment_budget_pins_selected_outlines_fades_and_uses_hysteretic_fallback() {
    let mut budget = EdgeSegmentBudget::new(100, 0.75, 0.10);

    let low = [
        EdgeOverlayCandidate {
            stable_order: 10,
            pinned: false,
            priority_rank: 0,
            segment_count: 30,
        },
        EdgeOverlayCandidate {
            stable_order: 20,
            pinned: true,
            priority_rank: 1,
            segment_count: 20,
        },
    ];
    let alloc_low = budget.allocate(&low, 1.0);
    assert_eq!(alloc_low.admitted_indices, vec![1, 0]);
    assert_eq!(alloc_low.fade_alpha, 1.0);
    assert!(!alloc_low.grouped_outline_fallback);

    let over = [
        EdgeOverlayCandidate {
            stable_order: 1,
            pinned: false,
            priority_rank: 0,
            segment_count: 80,
        },
        EdgeOverlayCandidate {
            stable_order: 2,
            pinned: true,
            priority_rank: 5,
            segment_count: 40,
        },
    ];
    let alloc_over = budget.allocate(&over, 1.0);
    assert!(alloc_over.grouped_outline_fallback);
    assert_eq!(alloc_over.admitted_indices, vec![1]);
    assert_eq!(alloc_over.fade_alpha, MIN_FADE_ALPHA);

    let band = [
        EdgeOverlayCandidate {
            stable_order: 1,
            pinned: false,
            priority_rank: 0,
            segment_count: 55,
        },
        EdgeOverlayCandidate {
            stable_order: 2,
            pinned: true,
            priority_rank: 1,
            segment_count: 40,
        },
    ];
    let alloc_band = budget.allocate(&band, 1.0);
    assert!(alloc_band.grouped_outline_fallback);

    let recover = [
        EdgeOverlayCandidate {
            stable_order: 1,
            pinned: false,
            priority_rank: 0,
            segment_count: 45,
        },
        EdgeOverlayCandidate {
            stable_order: 2,
            pinned: true,
            priority_rank: 1,
            segment_count: 40,
        },
    ];
    let alloc_recover = budget.allocate(&recover, 1.0);
    assert!(!alloc_recover.grouped_outline_fallback);
    assert!(alloc_recover.fade_alpha < 1.0 && alloc_recover.fade_alpha > MIN_FADE_ALPHA);
}

#[test]
fn double_sided_thin_plate_suppresses_diagonal_and_keeps_outer_boundaries() {
    // Author a double-sided quad with interleaved opposite-wound triangles.
    let mut plate = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    plate.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ],
    );
    plate.insert_indices(Indices::U32(vec![
        0, 2, 1, // back of first triangle listed first
        0, 1, 2, // front of first triangle
        0, 2, 3, // front of second triangle
        0, 3, 2, // back of second triangle
    ]));

    let extracted = extract_feature_edges(&plate, 30).expect("double-sided plate extracts outline");
    assert_eq!(extracted.segments.len(), 4);
    assert_eq!(extracted.boundary_count, 4);
    assert_eq!(extracted.non_manifold_count, 0);
    assert_eq!(extracted.crease_count, 0);
}

#[test]
fn double_sided_right_angle_bracket_preserves_bend_crease_and_suppresses_diagonals() {
    let mut bracket = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    bracket.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 1.0, 1.0],
        ],
    );
    bracket.insert_indices(Indices::U32(vec![
        // XY plate front + back
        0, 1, 2, 0, 2, 3, 0, 2, 1, 0, 3, 2, // YZ plate front + back
        0, 3, 5, 0, 5, 4, 0, 5, 3, 0, 4, 5,
    ]));

    let extracted = extract_feature_edges(&bracket, 30).expect("bracket extracts edges");
    assert_eq!(extracted.boundary_count, 6);
    assert_eq!(extracted.crease_count, 1);
    assert_eq!(extracted.non_manifold_count, 0);
    assert_eq!(extracted.segments.len(), 7);
}
