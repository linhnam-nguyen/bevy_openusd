use bevy::asset::Assets;
use usd_model::BlobId;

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

/// Builds a mesh with two disconnected strips whose triangles are interleaved
/// back-to-front so vertex-cache optimization always reorders them away from
/// canonical `0..T` order.
fn build_interleaved_strips_mesh(quads_per_strip: usize) -> Mesh {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut indices = Vec::new();
    let verts_per_strip = (quads_per_strip + 1) * 2;
    for strip in 0..2usize {
        let y_offset = (strip as f32) * 10.0;
        let z_offset = (strip as f32) * 0.5;
        for col in 0..=quads_per_strip {
            let x = col as f32;
            positions.push([x, y_offset, z_offset]);
            positions.push([x, y_offset + 1.0, z_offset]);
            normals.push([0.0, 0.0, 1.0]);
            normals.push([0.0, 0.0, 1.0]);
        }
    }
    let strip_b = verts_per_strip as u32;
    for col in 0..quads_per_strip {
        let a = (col * 2) as u32;
        let b = strip_b + a;
        // Interleave strip A and strip B triangles so cache locality is poor
        // in canonical order and `meshopt` must reorder triangles.
        indices.extend_from_slice(&[a, a + 2, a + 3]);
        indices.extend_from_slice(&[b, b + 2, b + 3]);
        indices.extend_from_slice(&[a, a + 3, a + 1]);
        indices.extend_from_slice(&[b, b + 3, b + 1]);
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

fn triangle_signatures(mesh: &Mesh) -> Vec<[VertexAttributeSignature; 3]> {
    let attrs = extract_validated_attributes(mesh).expect("validated mesh attributes");
    let indices =
        extract_validated_indices(mesh, attrs.positions.len()).expect("validated mesh indices");
    indices
        .chunks_exact(3)
        .map(|tri| {
            [
                vertex_signature(&attrs, tri[0] as usize).expect("vertex 0"),
                vertex_signature(&attrs, tri[1] as usize).expect("vertex 1"),
                vertex_signature(&attrs, tri[2] as usize).expect("vertex 2"),
            ]
        })
        .collect()
}

fn same_cyclic_triangle(
    a: [VertexAttributeSignature; 3],
    b: [VertexAttributeSignature; 3],
) -> bool {
    (a[0] == b[0] && a[1] == b[1] && a[2] == b[2])
        || (a[0] == b[1] && a[1] == b[2] && a[2] == b[0])
        || (a[0] == b[2] && a[1] == b[0] && a[2] == b[1])
}

#[test]
fn optimizes_hard_seam_cube_with_exact_reversible_source_triangles_and_u16_narrowing() {
    let source = build_cube_with_hard_seams();
    let source_snapshot = source.clone();
    let canonical_tris = triangle_signatures(&source);

    for mode in [OverdrawMode::Disabled, OverdrawMode::OpaqueQualified] {
        let derived = prepare_render_derivative(
            &source,
            SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
            mode,
        )
        .expect("static opaque hard-seam cube must produce a render derivative");

        assert_eq!(derived.overdraw_mode, mode);
        assert_eq!(derived.source_triangles.len(), 12);
        #[cfg(feature = "solari")]
        {
            assert_eq!(derived.index_width, IndexWidth::U32);
            assert!(matches!(derived.mesh.indices(), Some(Indices::U32(v)) if v.len() == 36));
        }
        #[cfg(not(feature = "solari"))]
        {
            assert_eq!(derived.index_width, IndexWidth::U16);
            assert!(matches!(derived.mesh.indices(), Some(Indices::U16(v)) if v.len() == 36));
        }

        // Verify the returned `source_triangles` mapping bijectively matches
        // every derived triangle back to its canonical source triangle.
        let derived_tris = triangle_signatures(&derived.mesh);
        assert_eq!(derived_tris.len(), canonical_tris.len());
        let mut seen_source = vec![false; canonical_tris.len()];
        for (out_tri, &src_tri) in derived.source_triangles.iter().enumerate() {
            let src_idx = src_tri as usize;
            assert!(!seen_source[src_idx], "duplicate source triangle mapping");
            seen_source[src_idx] = true;
            assert!(same_cyclic_triangle(
                derived_tris[out_tri],
                canonical_tris[src_idx]
            ));
        }
        assert!(seen_source.into_iter().all(|seen| seen));
    }

    // Canonical source mesh must remain completely untouched.
    assert_eq!(source, source_snapshot);
}

#[test]
fn preserve_order_surfaces_never_reorder_triangles_or_spend_derivative_budget() {
    let source = build_interleaved_strips_mesh(6);
    // Confirm the same fixture reorders away from canonical order when opaque,
    // proving the `PreserveOrder` assertions below are falsifiable.
    let opaque_derived = prepare_render_derivative(
        &source,
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        OverdrawMode::Disabled,
    )
    .expect("opaque interleaved mesh must reorder");
    assert!(
        opaque_derived
            .source_triangles
            .iter()
            .enumerate()
            .any(|(derived_tri, &src_tri)| derived_tri != src_tri as usize),
        "interleaved strips fixture must produce a non-identity triangle permutation"
    );

    for overdraw in [OverdrawMode::Disabled, OverdrawMode::OpaqueQualified] {
        assert!(
            prepare_render_derivative(
                &source,
                SurfaceTriangleOrderEligibility::PreserveOrder,
                overdraw,
            )
            .is_none(),
            "PreserveOrder surface must never run triangle reordering"
        );
        let mut budget = 8192;
        let outcome = apply_render_derivative_policy(
            source.clone(),
            "blob-transparent",
            1024,
            RenderDerivativePolicy::Enabled { overdraw },
            SurfaceTriangleOrderEligibility::PreserveOrder,
            &mut budget,
        );
        let AppliedRenderDerivative::Preserved(mesh) = outcome else {
            panic!("PreserveOrder surface must return Preserved canonical mesh");
        };
        assert_eq!(mesh, source);
        assert_eq!(budget, 8192);
    }
}

#[test]
fn opaque_derivative_registers_exact_bijection_and_restores_canonical_order_in_place() {
    let source = build_interleaved_strips_mesh(6);
    let canonical_tris = triangle_signatures(&source);
    let canonical_blob = BlobId("canonical-interleaved-strips".to_owned());

    let mut budget = MAX_IN_MEMORY_DERIVATIVE_BYTES;
    let AppliedRenderDerivative::Reordered {
        mesh: derived_mesh,
        source_triangles,
    } = apply_render_derivative_policy(
        source.clone(),
        &canonical_blob.0,
        2048,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::OpaqueQualified,
        },
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        &mut budget,
    )
    else {
        panic!("opaque interleaved mesh must produce a reordered derivative");
    };
    assert!(
        source_triangles
            .iter()
            .enumerate()
            .any(|(derived_tri, &src_tri)| derived_tri != src_tri as usize),
        "opaque derivative must have non-identity triangle order before restoration"
    );

    let mut meshes = Assets::<Mesh>::default();
    let handle = meshes.add(derived_mesh);
    let mesh_id = handle.id();
    let mut index = RenderDerivativeIndex::default();
    index.replace_pending_stage_entries([(mesh_id, canonical_blob.clone(), source_triangles)]);

    assert_eq!(index.canonical_blob_id(mesh_id), Some(&canonical_blob));
    assert!(index.has_reordered_triangles(mesh_id));
    assert!(index.has_any_reordered());

    let derived_tris = triangle_signatures(meshes.get(&handle).expect("derived mesh"));
    for (derived_tri, derived_sig) in derived_tris.iter().enumerate() {
        let src_tri = index
            .canonical_triangle_index(mesh_id, derived_tri)
            .expect("bijective canonical triangle index");
        assert!(same_cyclic_triangle(
            *derived_sig,
            canonical_tris[src_tri as usize]
        ));
    }

    assert!(index.restore_canonical_triangle_order(mesh_id, &mut meshes));
    assert_eq!(
        meshes.len(),
        1,
        "in-place restoration must not allocate a duplicate Mesh asset"
    );
    assert!(!index.has_reordered_triangles(mesh_id));
    assert!(!index.has_any_reordered());
    assert_eq!(index.canonical_triangle_index(mesh_id, 0), None);
    assert_eq!(
        index.canonical_blob_id(mesh_id),
        Some(&canonical_blob),
        "canonical BlobId must remain tracked after releasing source_triangles"
    );

    let restored_tris = triangle_signatures(meshes.get(&handle).expect("restored mesh"));
    assert_eq!(restored_tris.len(), canonical_tris.len());
    for (tri_idx, (restored, canonical)) in
        restored_tris.iter().zip(canonical_tris.iter()).enumerate()
    {
        assert!(
            same_cyclic_triangle(*restored, *canonical),
            "restored triangle slot {tri_idx} must match canonical triangle slot {tri_idx}"
        );
    }
    assert!(
        !index.restore_canonical_triangle_order(mesh_id, &mut meshes),
        "second restoration call must be an idempotent no-op"
    );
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

    let derived = prepare_render_derivative(
        &mesh,
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        OverdrawMode::OpaqueQualified,
    )
    .expect("indexed subset must compact unused vertices safely");

    assert_eq!(derived.mesh.count_vertices(), 4);
    assert_eq!(derived.index_width, IndexWidth::U16);
    assert_eq!(derived.source_triangles.len(), 2);
}

#[test]
fn keeps_u32_indices_when_vertex_count_exceeds_u16_max_and_restores_u32_in_place() {
    let quads_per_strip = 16_500usize; // (16_501 * 2) * 2 = 66_004 > u16::MAX (65_535)
    let mesh = build_interleaved_strips_mesh(quads_per_strip);
    let canonical_tris = triangle_signatures(&mesh);

    let derived = prepare_render_derivative(
        &mesh,
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        OverdrawMode::Disabled,
    )
    .expect("large mesh above u16::MAX must stay U32");
    assert_eq!(derived.index_width, IndexWidth::U32);
    assert!(
        matches!(derived.mesh.indices(), Some(Indices::U32(v)) if v.len() == canonical_tris.len() * 3)
    );
    assert!(
        derived
            .source_triangles
            .iter()
            .enumerate()
            .any(|(d, &s)| d != s as usize),
        "large interleaved mesh must reorder away from identity"
    );

    let mut meshes = Assets::<Mesh>::default();
    let handle = meshes.add(derived.mesh);
    let mut index = RenderDerivativeIndex::default();
    index.replace_pending_stage_entries([(
        handle.id(),
        BlobId("large-u32".to_owned()),
        derived.source_triangles.into_boxed_slice(),
    )]);
    assert!(index.restore_canonical_triangle_order(handle.id(), &mut meshes));
    let restored_tris = triangle_signatures(meshes.get(&handle).expect("restored u32 mesh"));
    assert_eq!(restored_tris.len(), canonical_tris.len());
    for tri in [
        0,
        1,
        2,
        3,
        canonical_tris.len() / 2,
        canonical_tris.len() - 1,
    ] {
        assert!(same_cyclic_triangle(
            restored_tris[tri],
            canonical_tris[tri]
        ));
    }
}

#[test]
fn rejects_ineligible_non_indexed_degenerate_skinned_nan_and_non_triangle_meshes() {
    let opaque = SurfaceTriangleOrderEligibility::OpaqueReorderQualified;

    // 1. Non-indexed mesh
    let mut non_indexed = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    non_indexed.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    assert!(prepare_render_derivative(&non_indexed, opaque, OverdrawMode::Disabled).is_none());

    // 2. Degenerate triangle
    let mut degenerate = non_indexed.clone();
    degenerate.insert_indices(Indices::U32(vec![0, 1, 1]));
    assert!(prepare_render_derivative(&degenerate, opaque, OverdrawMode::Disabled).is_none());

    // 3. Out-of-range index
    let mut out_of_range = non_indexed.clone();
    out_of_range.insert_indices(Indices::U32(vec![0, 1, 9]));
    assert!(prepare_render_derivative(&out_of_range, opaque, OverdrawMode::Disabled).is_none());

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
    assert!(prepare_render_derivative(&skinned, opaque, OverdrawMode::Disabled).is_none());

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
    assert!(prepare_render_derivative(&nan_mesh, opaque, OverdrawMode::Disabled).is_none());

    // 6. Non-triangle topology
    let mut lines = Mesh::new(PrimitiveTopology::LineList, RenderAssetUsages::MAIN_WORLD);
    lines.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
    );
    lines.insert_indices(Indices::U32(vec![0, 1]));
    assert!(prepare_render_derivative(&lines, opaque, OverdrawMode::Disabled).is_none());
}

#[test]
fn hydration_policy_applies_render_derivative_within_budget_and_preserves_disabled_passthrough() {
    let source = build_cube_with_hard_seams();
    assert!(matches!(source.indices(), Some(Indices::U32(_))));

    // Disabled policy leaves hydrated mesh completely untouched and preserves budget.
    let mut budget = 1024;
    let AppliedRenderDerivative::Preserved(passthrough) = apply_render_derivative_policy(
        source.clone(),
        "blob-disabled",
        512,
        RenderDerivativePolicy::Disabled,
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        &mut budget,
    ) else {
        panic!("disabled policy must preserve mesh");
    };
    assert_eq!(passthrough, source);
    assert_eq!(budget, 1024);

    // Enabled policy optimizes eligible opaque mesh and charges both mesh and mapping bytes.
    let blob_id = "blob-enabled";
    let expected_cost = 512 + derivative_entry_bytes(12, blob_id);
    let AppliedRenderDerivative::Reordered {
        mesh: optimized,
        source_triangles,
    } = apply_render_derivative_policy(
        source.clone(),
        blob_id,
        512,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::OpaqueQualified,
        },
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        &mut budget,
    )
    else {
        panic!("opaque mesh within budget must produce reordered derivative");
    };
    assert_eq!(source_triangles.len(), 12);
    #[cfg(feature = "solari")]
    assert!(matches!(optimized.indices(), Some(Indices::U32(v)) if v.len() == 36));
    #[cfg(not(feature = "solari"))]
    assert!(matches!(optimized.indices(), Some(Indices::U16(v)) if v.len() == 36));
    assert_eq!(budget, 1024 - expected_cost);

    // Budget fitting mesh bytes alone but not the source_triangles correspondence entry
    // must conservatively preserve the canonical mesh.
    let mut tight_budget = 512;
    let AppliedRenderDerivative::Preserved(tight_fallback) = apply_render_derivative_policy(
        source.clone(),
        "blob-tight",
        512,
        RenderDerivativePolicy::Enabled {
            overdraw: OverdrawMode::Disabled,
        },
        SurfaceTriangleOrderEligibility::OpaqueReorderQualified,
        &mut tight_budget,
    ) else {
        panic!("budget smaller than mesh + correspondence entry must fall back");
    };
    assert_eq!(tight_fallback, source);
    assert_eq!(tight_budget, 512);
}

#[test]
fn derivative_index_stage_boundary_promotes_pending_and_clears_previous_stage() {
    let mut meshes = Assets::<Mesh>::default();
    let mesh_stage_1 = meshes.add(build_cube_with_hard_seams());
    let mesh_stage_2 = meshes.add(build_cube_with_hard_seams());
    let mut index = RenderDerivativeIndex::default();

    index.replace_pending_stage_entries([(
        mesh_stage_1.id(),
        BlobId("stage-1".to_owned()),
        (0u32..12).collect::<Vec<_>>().into_boxed_slice(),
    )]);
    // Activation boundary promotes staged Stage 1 entries to Active.
    index.reset_for_stage_boundary();
    assert_eq!(
        index.canonical_blob_id(mesh_stage_1.id()),
        Some(&BlobId("stage-1".to_owned()))
    );

    // Stage 2 hydrates new pending entries; next stage boundary drops Stage 1
    // and activates Stage 2.
    index.replace_pending_stage_entries([(
        mesh_stage_2.id(),
        BlobId("stage-2".to_owned()),
        (0u32..12).collect::<Vec<_>>().into_boxed_slice(),
    )]);
    index.reset_for_stage_boundary();
    assert_eq!(index.canonical_blob_id(mesh_stage_1.id()), None);
    assert_eq!(
        index.canonical_blob_id(mesh_stage_2.id()),
        Some(&BlobId("stage-2".to_owned()))
    );

    // Closing stage or activating without cache clears all active entries.
    index.reset_for_stage_boundary();
    assert_eq!(index.canonical_blob_id(mesh_stage_2.id()), None);
}
