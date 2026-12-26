//! Bidirectional Hausdorff equivalence over 3D line-segment sets.

use super::spatial::{
    Aabb3, Segment3, SpatialHashGrid, Vec3, effective_tol_sq, point_to_segment_distance_sq,
};

const MAX_EQUIVALENCE_SEGMENTS: usize = 100_000;
const MAX_CURVE_SUBDIVISION_NODES: usize = 65_536;
const UNCOVERED_INTERVAL_EPSILON: f64 = 1e-12;

/// Outcome of bidirectional Hausdorff equivalence over two 3D line-segment sets.
pub(super) enum SegmentSetEquivalence {
    Equivalent {
        max_deviation_meters: f64,
    },
    Changed {
        reason: String,
        observed_deviation_meters: Option<f64>,
    },
    Uncertain {
        reason: String,
    },
}

/// Verifies bidirectional Hausdorff equivalence between two 3D line-segment sets
/// within `tolerance_meters`.
///
/// Reused both for linear `BasisCurves` and for polygonal mesh boundary/hole loops.
#[must_use]
pub(super) fn verify_segment_sets_equivalent(
    segs_a: &[Segment3],
    segs_b: &[Segment3],
    tolerance_meters: f64,
) -> SegmentSetEquivalence {
    if segs_a.len() > MAX_EQUIVALENCE_SEGMENTS || segs_b.len() > MAX_EQUIVALENCE_SEGMENTS {
        return SegmentSetEquivalence::Uncertain {
            reason: format!(
                "segment count ({}, {}) exceeds curve equivalence budget of {MAX_EQUIVALENCE_SEGMENTS}",
                segs_a.len(),
                segs_b.len()
            ),
        };
    }

    if segs_a.is_empty() && segs_b.is_empty() {
        return SegmentSetEquivalence::Equivalent {
            max_deviation_meters: 0.0,
        };
    }
    if segs_a.is_empty() || segs_b.is_empty() {
        return SegmentSetEquivalence::Changed {
            reason: "curve segment set changed between empty and non-empty".to_owned(),
            observed_deviation_meters: None,
        };
    }

    let aabb_a = segments_aabb(segs_a);
    let aabb_b = segments_aabb(segs_b);
    let aabb_delta = aabb_a.max_axis_delta(&aabb_b);
    if aabb_delta > tolerance_meters {
        return SegmentSetEquivalence::Changed {
            reason: "curve bounding box differs beyond tolerance".to_owned(),
            observed_deviation_meters: Some(aabb_delta),
        };
    }

    let aabbs_a: Vec<Aabb3> = segs_a.iter().map(|s| s.aabb).collect();
    let aabbs_b: Vec<Aabb3> = segs_b.iter().map(|s| s.aabb).collect();
    let grid_a = SpatialHashGrid::build(&aabbs_a, tolerance_meters);
    let grid_b = SpatialHashGrid::build(&aabbs_b, tolerance_meters);

    let dev_ab = match verify_segments_covered_by(segs_a, segs_b, &grid_b, tolerance_meters) {
        SegmentSetEquivalence::Equivalent {
            max_deviation_meters,
        } => max_deviation_meters,
        other => return other,
    };

    let dev_ba = match verify_segments_covered_by(segs_b, segs_a, &grid_a, tolerance_meters) {
        SegmentSetEquivalence::Equivalent {
            max_deviation_meters,
        } => max_deviation_meters,
        other => return other,
    };

    SegmentSetEquivalence::Equivalent {
        max_deviation_meters: dev_ab.max(dev_ba),
    }
}

fn verify_segments_covered_by(
    source: &[Segment3],
    target: &[Segment3],
    target_grid: &SpatialHashGrid,
    tolerance_meters: f64,
) -> SegmentSetEquivalence {
    let eff_tol_sq = effective_tol_sq(tolerance_meters);
    let mut point_cands = Vec::new();
    let mut seg_cands = Vec::new();
    let mut intervals = Vec::new();
    let mut next_intervals = Vec::new();
    let mut stack: Vec<(Vec3, Vec3)> = Vec::new();
    let mut nodes_used: usize = 0;
    let mut max_dev_m: f64 = 0.0;

    for &seg in source {
        let mid = seg.midpoint();
        let d_a = match point_distance_to_segments(
            seg.a,
            target,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        ) {
            Ok(d) => d,
            Err(witness) => {
                return SegmentSetEquivalence::Changed {
                    reason: "curve endpoint deviates beyond tolerance".to_owned(),
                    observed_deviation_meters: Some(witness),
                };
            }
        };
        let d_b = match point_distance_to_segments(
            seg.b,
            target,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        ) {
            Ok(d) => d,
            Err(witness) => {
                return SegmentSetEquivalence::Changed {
                    reason: "curve endpoint deviates beyond tolerance".to_owned(),
                    observed_deviation_meters: Some(witness),
                };
            }
        };
        let d_mid = match point_distance_to_segments(
            mid,
            target,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        ) {
            Ok(d) => d,
            Err(witness) => {
                return SegmentSetEquivalence::Changed {
                    reason: "curve midpoint deviates beyond tolerance".to_owned(),
                    observed_deviation_meters: Some(witness),
                };
            }
        };
        max_dev_m = max_dev_m.max(d_a).max(d_b).max(d_mid);

        // Shortcut B: 1-Lipschitz ball certificate.
        if d_mid + 0.5 * seg.length() <= tolerance_meters {
            continue;
        }

        target_grid.query_aabb(seg.aabb.inflated(tolerance_meters), &mut seg_cands);

        // Shortcut A: single-segment convex certificate.
        if single_segment_covers(seg.a, seg.b, target, &seg_cands, eff_tol_sq) {
            continue;
        }

        // Shortcut C: exact 1D interval subtraction along `seg`.
        if let Some(uncovered_mid) = try_interval_subtraction(
            seg,
            target,
            &seg_cands,
            eff_tol_sq,
            &mut intervals,
            &mut next_intervals,
            &mut max_dev_m,
        ) {
            match point_distance_to_segments(
                uncovered_mid,
                target,
                target_grid,
                eff_tol_sq,
                &mut point_cands,
            ) {
                Ok(d) => max_dev_m = max_dev_m.max(d),
                Err(witness) => {
                    return SegmentSetEquivalence::Changed {
                        reason: "curve segment has uncovered region beyond tolerance".to_owned(),
                        observed_deviation_meters: Some(witness),
                    };
                }
            }
        } else {
            continue;
        }

        // Fallback: bounded adaptive midpoint bisection.
        stack.clear();
        stack.push((seg.a, seg.b));
        while let Some((p0, p1)) = stack.pop() {
            let sub_mid = p0.add(p1).scale(0.5);
            let d_sub = match point_distance_to_segments(
                sub_mid,
                target,
                target_grid,
                eff_tol_sq,
                &mut point_cands,
            ) {
                Ok(d) => d,
                Err(witness) => {
                    return SegmentSetEquivalence::Changed {
                        reason: "curve deviates beyond tolerance".to_owned(),
                        observed_deviation_meters: Some(witness),
                    };
                }
            };
            max_dev_m = max_dev_m.max(d_sub);

            if d_sub + 0.5 * p0.distance(p1) <= tolerance_meters {
                continue;
            }
            if single_segment_covers(p0, p1, target, &seg_cands, eff_tol_sq) {
                continue;
            }
            if nodes_used + 2 > MAX_CURVE_SUBDIVISION_NODES {
                return SegmentSetEquivalence::Uncertain {
                    reason: "curve equivalence exceeded adaptive subdivision budget".to_owned(),
                };
            }
            nodes_used += 2;
            stack.push((p0, sub_mid));
            stack.push((sub_mid, p1));
        }
    }

    SegmentSetEquivalence::Equivalent {
        max_deviation_meters: max_dev_m,
    }
}

fn single_segment_covers(
    p0: Vec3,
    p1: Vec3,
    target: &[Segment3],
    candidates: &[usize],
    eff_tol_sq: f64,
) -> bool {
    candidates.iter().any(|&idx| {
        let s = target[idx];
        point_to_segment_distance_sq(p0, s.a, s.b) <= eff_tol_sq
            && point_to_segment_distance_sq(p1, s.a, s.b) <= eff_tol_sq
    })
}

/// Attempts exact 1D interval subtraction along `seg`.
///
/// Returns `None` when `seg` is completely covered, or `Some(midpoint_3d)` of the
/// largest remaining uncovered sub-interval as an immediate witness probe.
fn try_interval_subtraction(
    seg: Segment3,
    target: &[Segment3],
    candidates: &[usize],
    eff_tol_sq: f64,
    intervals: &mut Vec<(f64, f64)>,
    next_intervals: &mut Vec<(f64, f64)>,
    max_dev_m: &mut f64,
) -> Option<Vec3> {
    let seg_len = seg.length();
    let Some(dir) = seg.b.sub(seg.a).normalized() else {
        return None;
    };

    intervals.clear();
    intervals.push((0.0, seg_len));

    for &idx in candidates {
        if intervals.is_empty() {
            return None;
        }
        let s = target[idx];
        let t_a = s.a.sub(seg.a).dot(dir);
        let t_b = s.b.sub(seg.a).dot(dir);
        let lo = t_a.min(t_b).clamp(0.0, seg_len);
        let hi = t_a.max(t_b).clamp(0.0, seg_len);
        if hi - lo <= UNCOVERED_INTERVAL_EPSILON {
            continue;
        }

        let q_lo = seg.a.add(dir.scale(lo));
        let q_hi = seg.a.add(dir.scale(hi));
        let d_lo_sq = point_to_segment_distance_sq(q_lo, s.a, s.b);
        let d_hi_sq = point_to_segment_distance_sq(q_hi, s.a, s.b);
        if d_lo_sq > eff_tol_sq || d_hi_sq > eff_tol_sq {
            continue;
        }
        *max_dev_m = max_dev_m.max(d_lo_sq.sqrt()).max(d_hi_sq.sqrt());

        next_intervals.clear();
        for &(i0, i1) in intervals.iter() {
            if hi <= i0 || lo >= i1 {
                next_intervals.push((i0, i1));
            } else {
                if lo - i0 > UNCOVERED_INTERVAL_EPSILON {
                    next_intervals.push((i0, lo));
                }
                if i1 - hi > UNCOVERED_INTERVAL_EPSILON {
                    next_intervals.push((hi, i1));
                }
            }
        }
        std::mem::swap(intervals, next_intervals);
    }

    let mut largest: Option<(f64, f64)> = None;
    let mut largest_len = 0.0;
    for &(i0, i1) in intervals.iter() {
        let span = i1 - i0;
        if span > largest_len {
            largest_len = span;
            largest = Some((i0, i1));
        }
    }

    if largest_len <= UNCOVERED_INTERVAL_EPSILON {
        None
    } else {
        let (u0, u1) = largest?;
        Some(seg.a.add(dir.scale(0.5 * (u0 + u1))))
    }
}

fn point_distance_to_segments(
    point: Vec3,
    target: &[Segment3],
    target_grid: &SpatialHashGrid,
    eff_tol_sq: f64,
    cand_buf: &mut Vec<usize>,
) -> Result<f64, f64> {
    target_grid.query_point(point, cand_buf);
    let mut best_sq = f64::INFINITY;
    for &idx in cand_buf.iter() {
        let s = target[idx];
        let d_sq = point_to_segment_distance_sq(point, s.a, s.b);
        if d_sq < best_sq {
            best_sq = d_sq;
        }
    }
    if best_sq <= eff_tol_sq {
        return Ok(best_sq.sqrt());
    }

    // Exact linear scan verifies true distance even if grid quantization missed a boundary cell.
    let mut exact_sq = best_sq;
    for s in target {
        let d_sq = point_to_segment_distance_sq(point, s.a, s.b);
        if d_sq < exact_sq {
            exact_sq = d_sq;
        }
    }
    if exact_sq <= eff_tol_sq {
        return Ok(exact_sq.sqrt());
    }
    Err(exact_sq.sqrt())
}

fn segments_aabb(segments: &[Segment3]) -> Aabb3 {
    let mut aabb = segments[0].aabb;
    for seg in &segments[1..] {
        aabb.expand_aabb(seg.aabb);
    }
    aabb
}
