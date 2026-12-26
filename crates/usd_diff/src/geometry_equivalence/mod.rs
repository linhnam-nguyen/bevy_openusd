//! Pure-Rust progressive physical geometry equivalence engine over authored USD specs.
//!
//! Evaluates exact source geometry attributes normalized to canonical meters without
//! reading any derived render payload, bounding-box proxy, or GPU signature.

mod curves;
mod mesh;
mod normalize;
mod primitives;
mod segments;
mod spatial;

use usd_model::{
    DerivedSemanticIndex, EngineeringEntityKey, GeometryEquivalenceOutcome,
    GeometryEquivalenceRecord,
};

use self::normalize::{SliceView, collect_prim_geometry_snapshot, merge_outcomes};

/// Identifies one paired geometry prim across baseline and target layers.
pub(crate) struct GeometryPrimPair<'a> {
    pub(crate) baseline_layer_id: &'a str,
    pub(crate) target_layer_id: &'a str,
    pub(crate) baseline_prim_path: &'a str,
    pub(crate) target_prim_path: &'a str,
    pub(crate) attributed_engineering_key: Option<&'a EngineeringEntityKey>,
    pub(crate) technical_change_ids: Vec<u32>,
}

/// Evaluates progressive physical geometry equivalence between a paired baseline and
/// target prim using only authored source geometry specs and stage unit context.
#[must_use]
pub(crate) fn evaluate_prim_geometry_equivalence(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    pair: &GeometryPrimPair<'_>,
    tolerance_nanometers: u64,
) -> GeometryEquivalenceRecord {
    let base_snap =
        collect_prim_geometry_snapshot(baseline, pair.baseline_layer_id, pair.baseline_prim_path);
    let target_snap =
        collect_prim_geometry_snapshot(target, pair.target_layer_id, pair.target_prim_path);
    let schema_type = target_snap
        .schema_type
        .or(base_snap.schema_type)
        .map(str::to_owned);

    let outcome = evaluate_snapshots(
        &base_snap,
        &target_snap,
        baseline,
        target,
        tolerance_nanometers,
    );

    GeometryEquivalenceRecord {
        layer_id: pair.target_layer_id.to_owned(),
        baseline_prim_path: pair.baseline_prim_path.to_owned(),
        target_prim_path: pair.target_prim_path.to_owned(),
        schema_type,
        attributed_engineering_key: pair.attributed_engineering_key.cloned(),
        tolerance_nanometers,
        outcome,
        technical_change_ids: pair.technical_change_ids.clone(),
    }
}

/// Returns `true` when `field_name` is a physical representation attribute that may
/// be suppressed at the engineering rollup level once physical equivalence is proven.
#[must_use]
pub(crate) fn is_suppressible_geometry_field(field_name: Option<&str>) -> bool {
    matches!(
        field_name,
        Some(
            "points"
                | "faceVertexCounts"
                | "faceVertexIndices"
                | "holeIndices"
                | "orientation"
                | "extent"
                | "curveVertexCounts"
                | "wrap"
                | "widths"
                | "size"
                | "radius"
                | "radiusTop"
                | "radiusBottom"
                | "height"
                | "width"
                | "length"
                | "axis"
        )
    )
}

fn evaluate_snapshots(
    base_snap: &normalize::PrimGeometrySnapshot<'_>,
    target_snap: &normalize::PrimGeometrySnapshot<'_>,
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    tolerance_nanometers: u64,
) -> GeometryEquivalenceOutcome {
    let units = match normalize::validate_stage_units(&baseline.stage_units, &target.stage_units) {
        Ok(factors) => factors,
        Err(outcome) => return outcome,
    };

    if let Some(early_outcome) = normalize::precheck_and_exact_equal(base_snap, target_snap, &units)
    {
        return early_outcome;
    }

    let Some(schema_name) = base_snap.schema_type else {
        return GeometryEquivalenceOutcome::Uncertain {
            reason: "geometry prim has no authored schema typeName".to_owned(),
        };
    };

    let primary_required_attr = match schema_name {
        "Mesh" | "BasisCurves" => Some("points"),
        s if primitives::is_analytic_primitive_schema(s) => None,
        other => {
            return GeometryEquivalenceOutcome::Uncertain {
                reason: format!(
                    "physical geometry equivalence is not supported for schema '{other}'"
                ),
            };
        }
    };

    let slices =
        match normalize::build_evaluation_schedule(base_snap, target_snap, primary_required_attr) {
            Ok(slices) => slices,
            Err(outcome) => return outcome,
        };

    let tol_m = normalize::tolerance_meters(tolerance_nanometers);
    let mut aggregated: Option<GeometryEquivalenceOutcome> = None;

    for slice in slices {
        let base_view = SliceView::new(base_snap, slice);
        let target_view = SliceView::new(target_snap, slice);

        let (slice_outcome, actual_target_aabb) = match schema_name {
            "Mesh" => mesh::evaluate_mesh_slice(
                &base_view,
                &target_view,
                &units,
                tolerance_nanometers,
                tol_m,
            ),
            "BasisCurves" => curves::evaluate_basis_curves_slice(
                &base_view,
                &target_view,
                &units,
                tolerance_nanometers,
                tol_m,
            ),
            s => primitives::evaluate_primitive_slice(
                s,
                &base_view,
                &target_view,
                &units,
                tolerance_nanometers,
                tol_m,
            ),
        };

        let checked = normalize::verify_target_extent(
            &target_view,
            units.target_meters_per_unit,
            actual_target_aabb,
            tol_m,
            slice_outcome,
        );
        aggregated = Some(merge_outcomes(aggregated, checked));
    }

    aggregated.unwrap_or(GeometryEquivalenceOutcome::ExactEqual)
}
