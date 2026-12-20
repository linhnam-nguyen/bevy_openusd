use super::*;

#[test]
fn rectangle_operations_preserve_existing_selection_on_overflow() {
    let prior: Vec<_> = (0..MAX_SELECTION_TARGETS)
        .map(|index| SceneAnchor::active_session(format!("/item{index}")))
        .collect();
    let next = SceneAnchor::active_session("/new");
    assert!(matches!(
        checked_targets(vec![next.clone()], SelectionOperation::Add, &prior),
        Err(RectangleError::Capacity)
    ));
    assert!(
        checked_targets(vec![prior[0].clone()], SelectionOperation::Add, &prior)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        checked_targets(
            vec![prior[0].clone(), next.clone()],
            SelectionOperation::Remove,
            &prior
        )
        .unwrap(),
        vec![prior[0].clone()]
    );
    assert_eq!(
        checked_targets(vec![next.clone()], SelectionOperation::Replace, &prior).unwrap(),
        vec![next]
    );
    assert!(
        checked_targets(vec![], SelectionOperation::Replace, &prior)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn invalid_late_index_is_rejected_before_geometric_early_exit() {
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::Indices;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.5], [0.2, 0.0, 0.5], [0.0, 0.2, 0.5]],
    );
    mesh.insert_indices(Indices::U32(vec![0, 1, 2, 0, 1, 99]));
    let mut vertices = 20;
    let mut indices = 20;
    assert!(matches!(
        source_bounds(&mesh, &mut vertices, &mut indices),
        Err(RectangleError::Geometry(GeometryError::InvalidGeometry))
    ));
}

#[test]
fn crossing_terminates_after_first_qualified_triangle() {
    use bevy::asset::RenderAssetUsages;
    use bevy::math::DVec2;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [-0.1, -0.1, 0.5],
            [0.1, -0.1, 0.5],
            [0.0, 0.1, 0.5],
            [0.8, 0.8, 0.5],
            [0.9, 0.8, 0.5],
            [0.8, 0.9, 0.5],
        ],
    );
    let mut vertices = 20;
    let mut indices = 20;
    source_bounds(&mesh, &mut vertices, &mut indices).unwrap();
    let rect = SelectionRectangle::from_content_pixels(
        DVec2::new(60.0, 40.0),
        DVec2::new(40.0, 60.0),
        DVec2::splat(100.0),
    )
    .unwrap();
    let mut query = GeometryQuery::new(rect, DMat4::IDENTITY, 1).unwrap();
    let mut coverage = OccurrenceCoverage::default();
    mesh_relations(
        &mesh,
        Part {
            transform: DMat4::IDENTITY,
            planes: &[],
            coverage: &mut coverage,
        },
        &mut query,
    )
    .unwrap();
    assert!(coverage.qualifies(super::super::rectangle_geometry::Direction::Crossing));
}

fn evaluate_unsupported_layout(
    crossing: bool,
    same_anchor: bool,
    offset: f32,
) -> Result<Vec<SceneAnchor>, RectangleError> {
    use bevy::asset::RenderAssetUsages;
    use bevy::math::DVec2;

    let mesh = |topology, offset: f32| {
        let mut mesh = Mesh::new(topology, RenderAssetUsages::MAIN_WORLD);
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [offset - 0.1, -0.1, 0.5],
                [offset + 0.1, -0.1, 0.5],
                [offset, 0.1, 0.5],
            ],
        );
        mesh
    };
    let supported = mesh(PrimitiveTopology::TriangleList, 0.0);
    let unsupported = mesh(PrimitiveTopology::TriangleStrip, offset);
    let selected = SceneAnchor::active_session("/Selected");
    let other = if same_anchor {
        selected.clone()
    } else {
        SceneAnchor::active_session("/Other")
    };
    let (start, end) = if crossing {
        (DVec2::new(60.0, 40.0), DVec2::new(40.0, 60.0))
    } else {
        (DVec2::new(40.0, 40.0), DVec2::new(60.0, 60.0))
    };
    let rect = SelectionRectangle::from_content_pixels(start, end, DVec2::splat(100.0))?;
    let mut query = GeometryQuery::new(rect, DMat4::IDENTITY, 8)?;
    let mut work = CoverageWork::default();
    for (anchor, mesh) in [(&selected, &supported), (&other, &unsupported)] {
        let bounds = source_bounds(
            mesh,
            &mut work.remaining_vertices,
            &mut work.remaining_indices,
        )?;
        work.part(
            anchor,
            DMat4::IDENTITY,
            bounds,
            &[],
            &query,
            GeometrySource::Mesh(mesh),
        )?;
    }
    work.evaluate(&mut query)
}

#[test]
fn disjoint_unsupported_layout_does_not_veto_other_occurrences() {
    let expected = vec![SceneAnchor::active_session("/Selected")];
    assert_eq!(
        evaluate_unsupported_layout(true, false, 0.8).unwrap(),
        expected
    );
    assert_eq!(
        evaluate_unsupported_layout(false, false, 0.8).unwrap(),
        expected
    );
    assert_eq!(
        evaluate_unsupported_layout(true, true, 0.8).unwrap(),
        expected
    );
}

#[test]
fn contributing_unsupported_layout_is_rejected_before_geometric_early_exit() {
    assert!(matches!(
        evaluate_unsupported_layout(true, true, 0.0),
        Err(RectangleError::UnsupportedMesh)
    ));
    assert!(matches!(
        evaluate_unsupported_layout(false, true, 0.8),
        Err(RectangleError::UnsupportedMesh)
    ));
}
