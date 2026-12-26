//! Progressive physical equivalence for linear UsdGeomBasisCurves.

use usd_model::{GeometryEquivalenceMethod, GeometryEquivalenceOutcome};

use super::normalize::{
    SliceView, UnitFactors, decode_bool, decode_exact_usize_array, decode_f64_array,
    decode_points_meters, decode_token, meters_to_nanometers_changed, meters_to_nanometers_clamped,
    quantize_point_meters,
};
use super::segments::{SegmentSetEquivalence, verify_segment_sets_equivalent};
use super::spatial::{Aabb3, Segment3, Vec3, VertexWelder, effective_tol_sq, rotate_slice};

const MIN_SEGMENT_LENGTH_METERS: f64 = 1e-9;

#[derive(Clone, Debug)]
enum CurveWidths {
    Absent,
    Constant(f64),
    PerCurve(Vec<f64>),
    PerVertex(Vec<f64>),
}

struct DecodedCurves {
    curves: Vec<Vec<Vec3>>,
    widths: CurveWidths,
    is_periodic: bool,
    aabb: Option<Aabb3>,
}

/// Evaluates progressive linear `BasisCurves` equivalence at one slice, returning
/// the outcome together with the normalized target AABB when available.
#[must_use]
pub(super) fn evaluate_basis_curves_slice(
    baseline: &SliceView<'_>,
    target: &SliceView<'_>,
    units: &UnitFactors,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    if let Some(early) = check_curve_schema_attributes(baseline, target) {
        return (early, None);
    }

    let is_periodic = match read_matching_wrap(baseline, target) {
        Ok(periodic) => periodic,
        Err(outcome) => return (outcome, None),
    };

    let base_curves = match decode_curves(baseline, units.baseline_meters_per_unit, is_periodic) {
        Ok(decoded) => decoded,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_curves = match decode_curves(target, units.target_meters_per_unit, is_periodic) {
        Ok(decoded) => decoded,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_aabb = target_curves.aabb;

    if matches!(base_curves.widths, CurveWidths::Absent)
        != matches!(target_curves.widths, CurveWidths::Absent)
    {
        return (
            GeometryEquivalenceOutcome::Changed {
                reason: "BasisCurves widths attribute presence changed".to_owned(),
                observed_deviation_nanometers: None,
            },
            target_aabb,
        );
    }

    if base_curves.curves.is_empty() && target_curves.curves.is_empty() {
        return (
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method: GeometryEquivalenceMethod::CanonicalPolylineSignature,
                max_observed_deviation_nanometers: 0,
            },
            None,
        );
    }
    if base_curves.curves.is_empty() || target_curves.curves.is_empty() {
        return (
            GeometryEquivalenceOutcome::Changed {
                reason: "BasisCurves changed between empty and non-empty curve set".to_owned(),
                observed_deviation_nanometers: None,
            },
            target_aabb,
        );
    }

    // Stage 3: CanonicalPolylineSignature.
    if let Some(max_dev_m) = try_canonical_polyline_signature(
        &base_curves,
        &target_curves,
        tolerance_nanometers,
        tolerance_meters,
    ) {
        return (
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method: GeometryEquivalenceMethod::CanonicalPolylineSignature,
                max_observed_deviation_nanometers: meters_to_nanometers_clamped(
                    max_dev_m,
                    tolerance_nanometers,
                ),
            },
            target_aabb,
        );
    }

    // Stage 4: BidirectionalCurveEquivalence.
    let width_dev_m =
        match check_stage4_widths(&base_curves.widths, &target_curves.widths, tolerance_meters) {
            Ok(dev) => dev,
            Err(outcome) => return (outcome, target_aabb),
        };

    let segs_a = match extract_curve_segments(&base_curves) {
        Ok(segs) => segs,
        Err(reason) => {
            return (
                GeometryEquivalenceOutcome::Uncertain { reason },
                target_aabb,
            );
        }
    };
    let segs_b = match extract_curve_segments(&target_curves) {
        Ok(segs) => segs,
        Err(reason) => {
            return (
                GeometryEquivalenceOutcome::Uncertain { reason },
                target_aabb,
            );
        }
    };

    if !is_periodic
        && let Err(outcome) =
            verify_open_endpoints_match(&segs_a, &segs_b, tolerance_meters, tolerance_nanometers)
    {
        return (outcome, target_aabb);
    }

    let outcome = match verify_segment_sets_equivalent(&segs_a, &segs_b, tolerance_meters) {
        SegmentSetEquivalence::Equivalent {
            max_deviation_meters,
        } => GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::BidirectionalCurveEquivalence,
            max_observed_deviation_nanometers: meters_to_nanometers_clamped(
                max_deviation_meters.max(width_dev_m),
                tolerance_nanometers,
            ),
        },
        SegmentSetEquivalence::Changed {
            reason,
            observed_deviation_meters,
        } => GeometryEquivalenceOutcome::Changed {
            reason,
            observed_deviation_nanometers: observed_deviation_meters
                .map(meters_to_nanometers_changed),
        },
        SegmentSetEquivalence::Uncertain { reason } => {
            GeometryEquivalenceOutcome::Uncertain { reason }
        }
    };

    (outcome, target_aabb)
}

fn check_curve_schema_attributes(
    baseline: &SliceView<'_>,
    target: &SliceView<'_>,
) -> Option<GeometryEquivalenceOutcome> {
    let base_type = match baseline.attr_value("type") {
        None => None,
        Some(val) => match decode_token(val) {
            Some(tok) => Some(tok),
            None => {
                return Some(GeometryEquivalenceOutcome::Uncertain {
                    reason: "BasisCurves type attribute is not a token".to_owned(),
                });
            }
        },
    };
    let target_type = match target.attr_value("type") {
        None => None,
        Some(val) => match decode_token(val) {
            Some(tok) => Some(tok),
            None => {
                return Some(GeometryEquivalenceOutcome::Uncertain {
                    reason: "BasisCurves type attribute is not a token".to_owned(),
                });
            }
        },
    };

    // OpenUSD UsdGeomBasisCurves schema fallback for omitted `type` is "cubic".
    let base_effective = base_type.unwrap_or("cubic");
    let target_effective = target_type.unwrap_or("cubic");
    if base_effective != target_effective {
        return Some(GeometryEquivalenceOutcome::Changed {
            reason: format!(
                "BasisCurves type changed between '{base_effective}' and '{target_effective}'"
            ),
            observed_deviation_nanometers: None,
        });
    }
    if base_effective != "linear" {
        return Some(GeometryEquivalenceOutcome::Uncertain {
            reason: format!("non-linear BasisCurves type '{base_effective}' is not supported"),
        });
    }

    for (side_label, view) in [("baseline", baseline), ("target", target)] {
        if let Some(basis_val) = view.attr_value("basis") {
            match decode_token(basis_val) {
                Some("none" | "linear") => {}
                Some(other) => {
                    return Some(GeometryEquivalenceOutcome::Uncertain {
                        reason: format!(
                            "{side_label} BasisCurves has unsupported cubic basis '{other}'"
                        ),
                    });
                }
                None => {
                    return Some(GeometryEquivalenceOutcome::Uncertain {
                        reason: format!("{side_label} BasisCurves basis attribute is not a token"),
                    });
                }
            }
        }
    }

    let base_ds = match baseline.attr_value("doubleSided") {
        None => false,
        Some(v) => match decode_bool(v) {
            Some(flag) => flag,
            None => {
                return Some(GeometryEquivalenceOutcome::Uncertain {
                    reason: "BasisCurves doubleSided attribute is not a boolean".to_owned(),
                });
            }
        },
    };
    let target_ds = match target.attr_value("doubleSided") {
        None => false,
        Some(v) => match decode_bool(v) {
            Some(flag) => flag,
            None => {
                return Some(GeometryEquivalenceOutcome::Uncertain {
                    reason: "BasisCurves doubleSided attribute is not a boolean".to_owned(),
                });
            }
        },
    };
    if base_ds != target_ds {
        return Some(GeometryEquivalenceOutcome::Changed {
            reason: "BasisCurves doubleSided attribute changed".to_owned(),
            observed_deviation_nanometers: None,
        });
    }

    let base_orient = match baseline.attr_value("orientation") {
        None => "rightHanded",
        Some(v) => match decode_token(v) {
            Some(tok @ ("rightHanded" | "leftHanded")) => tok,
            _ => {
                return Some(GeometryEquivalenceOutcome::Uncertain {
                    reason: "BasisCurves orientation attribute has unrecognized value".to_owned(),
                });
            }
        },
    };
    let target_orient = match target.attr_value("orientation") {
        None => "rightHanded",
        Some(v) => match decode_token(v) {
            Some(tok @ ("rightHanded" | "leftHanded")) => tok,
            _ => {
                return Some(GeometryEquivalenceOutcome::Uncertain {
                    reason: "BasisCurves orientation attribute has unrecognized value".to_owned(),
                });
            }
        },
    };
    if base_orient != target_orient {
        return Some(GeometryEquivalenceOutcome::Changed {
            reason: "BasisCurves orientation attribute changed".to_owned(),
            observed_deviation_nanometers: None,
        });
    }

    None
}

fn read_matching_wrap(
    baseline: &SliceView<'_>,
    target: &SliceView<'_>,
) -> Result<bool, GeometryEquivalenceOutcome> {
    let base_wrap =
        read_wrap(baseline).map_err(|reason| GeometryEquivalenceOutcome::Uncertain { reason })?;
    let target_wrap =
        read_wrap(target).map_err(|reason| GeometryEquivalenceOutcome::Uncertain { reason })?;
    if base_wrap != target_wrap {
        return Err(GeometryEquivalenceOutcome::Changed {
            reason: format!("BasisCurves wrap changed from '{base_wrap}' to '{target_wrap}'"),
            observed_deviation_nanometers: None,
        });
    }
    Ok(target_wrap == "periodic")
}

fn read_wrap(view: &SliceView<'_>) -> Result<&'static str, String> {
    match view.attr_value("wrap") {
        None => Ok("nonperiodic"),
        Some(value) => match decode_token(value) {
            Some("nonperiodic") => Ok("nonperiodic"),
            Some("periodic") => Ok("periodic"),
            Some(other) => Err(format!("BasisCurves wrap '{other}' is not supported")),
            None => Err("BasisCurves wrap attribute is not a token".to_owned()),
        },
    }
}

fn decode_curves(
    view: &SliceView<'_>,
    meters_per_unit: f64,
    is_periodic: bool,
) -> Result<DecodedCurves, String> {
    let points_val = view
        .attr_value("points")
        .ok_or_else(|| "BasisCurves is missing required 'points' attribute".to_owned())?;
    let counts_val = view.attr_value("curveVertexCounts").ok_or_else(|| {
        "BasisCurves is missing required 'curveVertexCounts' attribute".to_owned()
    })?;

    let points = decode_points_meters(points_val, meters_per_unit)?;
    let counts = decode_exact_usize_array(counts_val, "curveVertexCounts")?;

    let mut total_vertices: usize = 0;
    for &count in &counts {
        if count < 2 {
            return Err(format!(
                "BasisCurves curveVertexCounts contains curve with {count} < 2 vertices"
            ));
        }
        total_vertices = total_vertices
            .checked_add(count)
            .ok_or_else(|| "BasisCurves curveVertexCounts overflowed usize".to_owned())?;
    }
    if total_vertices != points.len() {
        return Err(format!(
            "BasisCurves curveVertexCounts sum {total_vertices} does not match points length {}",
            points.len()
        ));
    }

    let widths = match view.attr_value("widths") {
        None => CurveWidths::Absent,
        Some(val) => {
            let raw = decode_f64_array(val, "widths")?;
            let mut scaled = Vec::with_capacity(raw.len());
            for w in raw {
                let meters = w * meters_per_unit;
                if !meters.is_finite() || meters < 0.0 {
                    return Err(format!(
                        "BasisCurves widths contains invalid value {meters}"
                    ));
                }
                scaled.push(meters);
            }
            if scaled.len() == 1 {
                CurveWidths::Constant(scaled[0])
            } else if scaled.len() == counts.len() {
                CurveWidths::PerCurve(scaled)
            } else if scaled.len() == points.len() {
                CurveWidths::PerVertex(scaled)
            } else {
                return Err(format!(
                    "BasisCurves widths length {} does not match constant, curve count {}, or vertex count {}",
                    scaled.len(),
                    counts.len(),
                    points.len()
                ));
            }
        }
    };

    let mut curves = Vec::with_capacity(counts.len());
    let mut aabb: Option<Aabb3> = None;
    let mut offset = 0;
    for count in counts {
        let slice = &points[offset..offset + count];
        offset += count;
        for &pt in slice {
            match &mut aabb {
                Some(box3) => box3.expand_point(pt),
                None => aabb = Some(Aabb3::from_point(pt)),
            }
        }
        for window in slice.windows(2) {
            if window[0].distance(window[1]) <= MIN_SEGMENT_LENGTH_METERS {
                return Err("BasisCurves contains degenerate zero-length segment".to_owned());
            }
        }
        if is_periodic && slice[count - 1].distance(slice[0]) <= MIN_SEGMENT_LENGTH_METERS {
            return Err("BasisCurves contains degenerate periodic closing segment".to_owned());
        }
        curves.push(slice.to_vec());
    }

    Ok(DecodedCurves {
        curves,
        widths,
        is_periodic,
        aabb,
    })
}

struct CanonicalCurve {
    quantized: Vec<[u64; 3]>,
    exact_points: Vec<Vec3>,
    vertex_widths: Option<Vec<f64>>,
}

fn try_canonical_polyline_signature(
    base: &DecodedCurves,
    target: &DecodedCurves,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> Option<f64> {
    if base.curves.len() != target.curves.len() {
        return None;
    }

    let mut base_canon = canonicalize_curves(base, tolerance_nanometers)?;
    let mut target_canon = canonicalize_curves(target, tolerance_nanometers)?;
    base_canon.sort_by(|a, b| a.quantized.cmp(&b.quantized));
    target_canon.sort_by(|a, b| a.quantized.cmp(&b.quantized));

    let mut max_dev_m: f64 = 0.0;
    for (c_a, c_b) in base_canon.iter().zip(target_canon.iter()) {
        if c_a.quantized != c_b.quantized {
            return None;
        }
        for (&p_a, &p_b) in c_a.exact_points.iter().zip(c_b.exact_points.iter()) {
            let d = p_a.distance(p_b);
            if d > tolerance_meters {
                return None;
            }
            max_dev_m = max_dev_m.max(d);
        }
        match (&c_a.vertex_widths, &c_b.vertex_widths) {
            (None, None) => {}
            (Some(w_a), Some(w_b)) if w_a.len() == w_b.len() => {
                for (&va, &vb) in w_a.iter().zip(w_b.iter()) {
                    let dw = (va - vb).abs();
                    if dw > tolerance_meters {
                        return None;
                    }
                    max_dev_m = max_dev_m.max(dw);
                }
            }
            _ => return None,
        }
    }

    Some(max_dev_m)
}

fn canonicalize_curves(
    decoded: &DecodedCurves,
    tolerance_nanometers: u64,
) -> Option<Vec<CanonicalCurve>> {
    let mut result = Vec::with_capacity(decoded.curves.len());
    let mut vertex_offset = 0;

    for (curve_idx, pts) in decoded.curves.iter().enumerate() {
        let q_fwd: Vec<[u64; 3]> = pts
            .iter()
            .map(|&p| quantize_point_meters(p, tolerance_nanometers))
            .collect::<Option<Vec<_>>>()?;

        let widths_fwd: Option<Vec<f64>> = match &decoded.widths {
            CurveWidths::Absent => None,
            CurveWidths::Constant(w) => Some(vec![*w; pts.len()]),
            CurveWidths::PerCurve(ws) => Some(vec![ws[curve_idx]; pts.len()]),
            CurveWidths::PerVertex(ws) => {
                Some(ws[vertex_offset..vertex_offset + pts.len()].to_vec())
            }
        };
        vertex_offset += pts.len();

        let n = pts.len();
        let mut q_rev = q_fwd.clone();
        q_rev.reverse();
        let mut pts_rev = pts.clone();
        pts_rev.reverse();
        let widths_rev = widths_fwd.as_ref().map(|ws| {
            let mut r = ws.clone();
            r.reverse();
            r
        });

        let (best_q, best_pts, best_w) = if !decoded.is_periodic {
            if q_fwd <= q_rev {
                (q_fwd, pts.clone(), widths_fwd)
            } else {
                (q_rev, pts_rev, widths_rev)
            }
        } else {
            let mut best_q = q_fwd.clone();
            let mut best_pts = pts.clone();
            let mut best_w = widths_fwd.clone();

            for (cand_q, cand_pts, cand_w) in
                [(&q_fwd, pts, &widths_fwd), (&q_rev, &pts_rev, &widths_rev)]
            {
                for start in 0..n {
                    let rotated_q = rotate_slice(cand_q, start);
                    if rotated_q < best_q {
                        best_q = rotated_q;
                        best_pts = rotate_slice(cand_pts, start);
                        best_w = cand_w.as_ref().map(|ws| rotate_slice(ws, start));
                    }
                }
            }
            (best_q, best_pts, best_w)
        };

        result.push(CanonicalCurve {
            quantized: best_q,
            exact_points: best_pts,
            vertex_widths: best_w,
        });
    }

    Some(result)
}

fn check_stage4_widths(
    base: &CurveWidths,
    target: &CurveWidths,
    tolerance_meters: f64,
) -> Result<f64, GeometryEquivalenceOutcome> {
    match (base, target) {
        (CurveWidths::Absent, CurveWidths::Absent) => Ok(0.0),
        (CurveWidths::Absent, _) | (_, CurveWidths::Absent) => {
            Err(GeometryEquivalenceOutcome::Changed {
                reason: "BasisCurves widths attribute presence changed".to_owned(),
                observed_deviation_nanometers: None,
            })
        }
        _ => {
            let (b_min, b_max) = widths_min_max(base);
            let (t_min, t_max) = widths_min_max(target);
            if b_max + tolerance_meters < t_min || t_max + tolerance_meters < b_min {
                let gap = (t_min - b_max).max(b_min - t_max).max(0.0);
                return Err(GeometryEquivalenceOutcome::Changed {
                    reason: "BasisCurves widths differ beyond tolerance".to_owned(),
                    observed_deviation_nanometers: Some(meters_to_nanometers_changed(gap)),
                });
            }
            let b_uniform = (b_max - b_min) <= 1e-12;
            let t_uniform = (t_max - t_min) <= 1e-12;
            if b_uniform && t_uniform {
                let delta = (b_min - t_min).abs();
                if delta <= tolerance_meters {
                    Ok(delta)
                } else {
                    Err(GeometryEquivalenceOutcome::Changed {
                        reason: "BasisCurves uniform width changed beyond tolerance".to_owned(),
                        observed_deviation_nanometers: Some(meters_to_nanometers_changed(delta)),
                    })
                }
            } else {
                Err(GeometryEquivalenceOutcome::Uncertain {
                    reason: "spatially varying BasisCurves widths cannot be verified across differing polyline topologies".to_owned(),
                })
            }
        }
    }
}

fn widths_min_max(widths: &CurveWidths) -> (f64, f64) {
    match widths {
        CurveWidths::Absent => (0.0, 0.0),
        CurveWidths::Constant(w) => (*w, *w),
        CurveWidths::PerCurve(ws) | CurveWidths::PerVertex(ws) => {
            if ws.is_empty() {
                return (0.0, 0.0);
            }
            let mut min_w = f64::INFINITY;
            let mut max_w = f64::NEG_INFINITY;
            for &w in ws {
                min_w = min_w.min(w);
                max_w = max_w.max(w);
            }
            (min_w, max_w)
        }
    }
}

fn extract_curve_segments(decoded: &DecodedCurves) -> Result<Vec<Segment3>, String> {
    let mut segments = Vec::new();
    for pts in &decoded.curves {
        for window in pts.windows(2) {
            let seg = Segment3::try_new(window[0], window[1], MIN_SEGMENT_LENGTH_METERS)
                .ok_or_else(|| "BasisCurves contains degenerate zero-length segment".to_owned())?;
            segments.push(seg);
        }
        if decoded.is_periodic {
            let first = pts[0];
            let last = pts[pts.len() - 1];
            let seg =
                Segment3::try_new(last, first, MIN_SEGMENT_LENGTH_METERS).ok_or_else(|| {
                    "BasisCurves contains degenerate periodic closing segment".to_owned()
                })?;
            segments.push(seg);
        }
    }
    Ok(segments)
}

fn verify_open_endpoints_match(
    segs_a: &[Segment3],
    segs_b: &[Segment3],
    tolerance_meters: f64,
    tolerance_nanometers: u64,
) -> Result<(), GeometryEquivalenceOutcome> {
    let weld_eps = if tolerance_nanometers == 0 {
        1e-12
    } else {
        (tolerance_meters * 0.01).min(1e-7).max(1e-12)
    };
    let ends_a = collect_degree_one_endpoints(segs_a, weld_eps);
    let ends_b = collect_degree_one_endpoints(segs_b, weld_eps);

    if ends_a.is_empty() && ends_b.is_empty() {
        return Ok(());
    }
    if ends_a.is_empty() || ends_b.is_empty() {
        return Err(GeometryEquivalenceOutcome::Changed {
            reason: "BasisCurves open-endpoint topology differs".to_owned(),
            observed_deviation_nanometers: None,
        });
    }

    let eff_tol_sq = effective_tol_sq(tolerance_meters);
    for &pa in &ends_a {
        let mut best_sq = f64::INFINITY;
        for &pb in &ends_b {
            let d_sq = pa.distance_sq(pb);
            if d_sq < best_sq {
                best_sq = d_sq;
            }
        }
        if best_sq > eff_tol_sq {
            return Err(GeometryEquivalenceOutcome::Changed {
                reason: "BasisCurves open endpoint deviates beyond tolerance".to_owned(),
                observed_deviation_nanometers: Some(meters_to_nanometers_changed(best_sq.sqrt())),
            });
        }
    }
    for &pb in &ends_b {
        let mut best_sq = f64::INFINITY;
        for &pa in &ends_a {
            let d_sq = pb.distance_sq(pa);
            if d_sq < best_sq {
                best_sq = d_sq;
            }
        }
        if best_sq > eff_tol_sq {
            return Err(GeometryEquivalenceOutcome::Changed {
                reason: "BasisCurves open endpoint deviates beyond tolerance".to_owned(),
                observed_deviation_nanometers: Some(meters_to_nanometers_changed(best_sq.sqrt())),
            });
        }
    }

    Ok(())
}

fn collect_degree_one_endpoints(segments: &[Segment3], weld_eps: f64) -> Vec<Vec3> {
    let mut welder = VertexWelder::new(weld_eps);
    let mut degrees: Vec<usize> = Vec::new();
    for seg in segments {
        let u = welder.weld(seg.a);
        let v = welder.weld(seg.b);
        let needed = u.max(v) + 1;
        if degrees.len() < needed {
            degrees.resize(needed, 0);
        }
        degrees[u] += 1;
        degrees[v] += 1;
    }

    welder
        .into_reps()
        .into_iter()
        .zip(degrees)
        .filter_map(|(pt, deg)| (deg == 1).then_some(pt))
        .collect()
}
