use super::*;

fn build_cube_with_hard_seams() -> Mesh {
    // 6 faces * 4 unique vertices per face = 24 vertices with distinct normals,
    // UVs, tangents, and vertex colors across hard seams.
    let face_defs: [([f32; 3], [[f32; 3]; 4], [f32; 4]); 6] = [
        (
            [0.0, 0.0, 1.0],
            [
                [0.0, 0.0, 1.0],
                [1.0, 0.0, 1.0],
                [1.0, 1.0, 1.0],
                [0.0, 1.0, 1.0],
            ],
            [1.0, 0.0, 0.0, 1.0],
        ),
        (
            [0.0, 0.0, -1.0],
            [
                [1.0, 0.0, 0.0],
                [0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [1.0, 1.0, 0.0],
            ],
            [0.0, 1.0, 0.0, 1.0],
        ),
        (
            [1.0, 0.0, 0.0],
            [
                [1.0, 0.0, 1.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [1.0, 1.0, 1.0],
            ],
            [0.0, 0.0, 1.0, 1.0],
        ),
        (
            [-1.0, 0.0, 0.0],
            [
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 1.0],
                [0.0, 1.0, 1.0],
                [0.0, 1.0, 0.0],
            ],
            [1.0, 1.0, 0.0, 1.0],
        ),
        (
            [0.0, 1.0, 0.0],
            [
                [0.0, 1.0, 1.0],
                [1.0, 1.0, 1.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            [1.0, 0.0, 1.0, 1.0],
        ),
        (
            [0.0, -1.0, 0.0],
            [
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 0.0, 1.0],
                [0.0, 0.0, 1.0],
            ],
            [0.0, 1.0, 1.0, 1.0],
        ),
    ];

    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut tangents = Vec::new();
    let mut colors = Vec::new();
    let mut indices = Vec::new();

    for (face_idx, (normal, corners, color)) in face_defs.into_iter().enumerate() {
        let base = (face_idx * 4) as u32;
        for (corner_idx, corner) in corners.into_iter().enumerate() {
            positions.push(corner);
            normals.push(normal);
            uvs.push([
                if corner_idx == 1 || corner_idx == 2 {
                    1.0
                } else {
                    0.0
                },
                if corner_idx >= 2 { 1.0 } else { 0.0 },
            ]);
            tangents.push([1.0, 0.0, 0.0, 1.0]);
            colors.push(color);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uvs);
    mesh.insert_attribute(Mesh::ATTRIBUTE_TANGENT, tangents);
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

#[test]
fn optimizes_hard_seam_cube_with_exact_reversible_source_triangles_and_u16_narrowing() {
    let source = build_cube_with_hard_seams();
    let source_snapshot = source.clone();

    for mode in [OverdrawMode::Disabled, OverdrawMode::OpaqueQualified] {
        let derived = prepare_render_derivative(&source, mode)
            .expect("static opaque hard-seam cube must produce a render derivative");

        assert_eq!(derived.overdraw_mode, mode);
        assert_eq!(derived.index_width, IndexWidth::U16);
        assert_eq!(derived.triangle_count, 12);
        assert!(matches!(derived.mesh.indices(), Some(Indices::U16(v)) if v.len() == 36));

        // Independently verify exact cyclic-winding triangle-attribute bijection.
        let orig_attrs = extract_validated_attributes(&source).unwrap();
        let orig_indices = extract_validated_indices(&source, orig_attrs.positions.len()).unwrap();
        let derived_attrs = extract_validated_attributes(&derived.mesh).unwrap();
        let derived_indices =
            extract_validated_indices(&derived.mesh, derived_attrs.positions.len()).unwrap();
        assert_eq!(derived_indices.len(), orig_indices.len());
        let mut matched_source = vec![false; 12];
        for out_tri in 0..12 {
            let out_base = out_tri * 3;
            let d = [
                vertex_signature(&derived_attrs, derived_indices[out_base] as usize).unwrap(),
                vertex_signature(&derived_attrs, derived_indices[out_base + 1] as usize).unwrap(),
                vertex_signature(&derived_attrs, derived_indices[out_base + 2] as usize).unwrap(),
            ];
            let found = (0..12).find(|&src_tri| {
                if matched_source[src_tri] {
                    return false;
                }
                let orig_base = src_tri * 3;
                let o = [
                    vertex_signature(&orig_attrs, orig_indices[orig_base] as usize).unwrap(),
                    vertex_signature(&orig_attrs, orig_indices[orig_base + 1] as usize).unwrap(),
                    vertex_signature(&orig_attrs, orig_indices[orig_base + 2] as usize).unwrap(),
                ];
                (d[0] == o[0] && d[1] == o[1] && d[2] == o[2])
                    || (d[0] == o[1] && d[1] == o[2] && d[2] == o[0])
                    || (d[0] == o[2] && d[1] == o[0] && d[2] == o[1])
            });
            let src_tri =
                found.expect("every derived triangle must match a unique source triangle");
            matched_source[src_tri] = true;
        }
        assert!(matched_source.into_iter().all(|seen| seen));
    }

    // Canonical source mesh must remain completely untouched.
    assert_eq!(source, source_snapshot);
}

#[test]
fn handles_indexed_subset_with_unused_vertices_accurately() {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    // Vertices 0, 1, 4, 6 are unused; only 2, 3, 5, 7 are referenced.
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [99.0, 99.0, 99.0],
            [88.0, 88.0, 88.0],
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [77.0, 77.0, 77.0],
            [1.0, 1.0, 0.0],
            [66.0, 66.0, 66.0],
            [0.0, 1.0, 0.0],
        ],
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_UV_0,
        vec![
            [9.0, 9.0],
            [8.0, 8.0],
            [0.0, 0.0],
            [1.0, 0.0],
            [7.0, 7.0],
            [1.0, 1.0],
            [6.0, 6.0],
            [0.0, 1.0],
        ],
    );
    mesh.insert_indices(Indices::U32(vec![2, 3, 5, 2, 5, 7]));

    let derived = prepare_render_derivative(&mesh, OverdrawMode::OpaqueQualified)
        .expect("indexed subset must compact unused vertices safely");

    assert_eq!(derived.mesh.count_vertices(), 4);
    assert_eq!(derived.index_width, IndexWidth::U16);
    assert_eq!(derived.triangle_count, 2);
}

#[test]
fn keeps_u32_indices_when_vertex_count_exceeds_u16_max() {
    let tri_count = 22_000usize;
    let vertex_count = tri_count * 3; // 66_000 > u16::MAX (65_535)
    let mut positions = Vec::with_capacity(vertex_count);
    let mut indices = Vec::with_capacity(vertex_count);
    for t in 0..tri_count {
        let x = t as f32;
        let base = (t * 3) as u32;
        positions.push([x, 0.0, 0.0]);
        positions.push([x + 0.5, 0.0, 0.0]);
        positions.push([x, 0.5, 0.0]);
        indices.extend_from_slice(&[base, base + 1, base + 2]);
    }

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_indices(Indices::U32(indices));

    let derived = prepare_render_derivative(&mesh, OverdrawMode::Disabled)
        .expect("large mesh above u16::MAX must stay U32");
    assert_eq!(derived.index_width, IndexWidth::U32);
    assert!(matches!(derived.mesh.indices(), Some(Indices::U32(v)) if v.len() == vertex_count));
}

#[test]
fn rejects_ineligible_non_indexed_degenerate_skinned_nan_and_non_triangle_meshes() {
    // 1. Non-indexed mesh
    let mut non_indexed = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    non_indexed.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    assert!(prepare_render_derivative(&non_indexed, OverdrawMode::Disabled).is_none());

    // 2. Degenerate triangle
    let mut degenerate = non_indexed.clone();
    degenerate.insert_indices(Indices::U32(vec![0, 1, 1]));
    assert!(prepare_render_derivative(&degenerate, OverdrawMode::Disabled).is_none());

    // 3. Out-of-range index
    let mut out_of_range = non_indexed.clone();
    out_of_range.insert_indices(Indices::U32(vec![0, 1, 9]));
    assert!(prepare_render_derivative(&out_of_range, OverdrawMode::Disabled).is_none());

    // 4. Skinned mesh
    let mut skinned = non_indexed.clone();
    skinned.insert_indices(Indices::U32(vec![0, 1, 2]));
    skinned.insert_attribute(
        Mesh::ATTRIBUTE_JOINT_INDEX,
        VertexAttributeValues::Uint16x4(vec![[0u16; 4]; 3]),
    );
    skinned.insert_attribute(
        Mesh::ATTRIBUTE_JOINT_WEIGHT,
        vec![[1.0f32, 0.0, 0.0, 0.0]; 3],
    );
    assert!(prepare_render_derivative(&skinned, OverdrawMode::Disabled).is_none());

    // 5. Non-finite position
    let mut nan_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    nan_mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[f32::NAN, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    nan_mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
    assert!(prepare_render_derivative(&nan_mesh, OverdrawMode::Disabled).is_none());

    // 6. Non-triangle topology
    let mut lines = Mesh::new(PrimitiveTopology::LineList, RenderAssetUsages::MAIN_WORLD);
    lines.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
    );
    lines.insert_indices(Indices::U32(vec![0, 1]));
    assert!(prepare_render_derivative(&lines, OverdrawMode::Disabled).is_none());
}

#[test]
fn hydration_policy_applies_render_derivative_within_budget_and_preserves_disabled_passthrough() {
    let source = build_cube_with_hard_seams();
    assert!(matches!(source.indices(), Some(Indices::U32(_))));

    // Disabled policy leaves hydrated mesh completely untouched and preserves budget.
    let mut budget = 1024;
    let passthrough = apply_render_derivative_policy(
        source.clone(),
        "blob-disabled",
        512,
        RenderDerivativePolicy::Disabled,
        OverdrawMode::OpaqueQualified,
        &mut budget,
    );
    assert_eq!(passthrough, source);
    assert_eq!(budget, 1024);

    // Enabled policy optimizes eligible mesh into U16 indices and decrements scratch budget.
    let optimized = apply_render_derivative_policy(
        source.clone(),
        "blob-enabled",
        512,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::OpaqueQualified,
        },
        OverdrawMode::OpaqueQualified,
        &mut budget,
    );
    assert!(matches!(optimized.indices(), Some(Indices::U16(v)) if v.len() == 36));
    assert_eq!(budget, 512);

    // When remaining budget is smaller than byte_size, policy falls back to original mesh.
    let over_budget = apply_render_derivative_policy(
        source.clone(),
        "blob-over-budget",
        1024,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::Disabled,
        },
        OverdrawMode::Disabled,
        &mut budget,
    );
    assert_eq!(over_budget, source);
    assert_eq!(budget, 512);
}
