//! Bidirectional surface coverage verification and planar convex subtraction.

use usd_model::{GeometryEquivalenceMethod, GeometryEquivalenceOutcome};

use super::super::normalize::{meters_to_nanometers_changed, meters_to_nanometers_clamped};
use super::super::segments::{SegmentSetEquivalence, verify_segment_sets_equivalent};
use super::super::spatial::{
    Aabb3, SpatialHashGrid, Triangle3, Vec2, Vec3, effective_tol_sq, orthonormal_basis,
    point_to_triangle_distance_sq,
};
use super::decode::{MIN_TRIANGLE_AREA_SQ_METERS, polygon_signed_area_2d};
use super::topology::extract_and_validate_topology;

const MAX_SUBDIVISION_NODES: usize = 65_536;
const COPLANAR_NORMAL_DOT_MIN: f64 = 0.99;
const MAX_UNCOVERED_POLYGONS: usize = 256;

pub(super) fn evaluate_bidirectional_surface(
    tris_a: &[Triangle3],
    tris_b: &[Triangle3],
    aabb_a_opt: Option<Aabb3>,
    aabb_b_opt: Option<Aabb3>,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> GeometryEquivalenceOutcome {
    if let (Some(aabb_a), Some(aabb_b)) = (aabb_a_opt, aabb_b_opt) {
        let aabb_delta = aabb_a.max_axis_delta(&aabb_b);
        if aabb_delta > tolerance_meters {
            return GeometryEquivalenceOutcome::Changed {
                reason: "mesh bounding box differs beyond tolerance".to_owned(),
                observed_deviation_nanometers: Some(meters_to_nanometers_changed(aabb_delta)),
            };
        }
    }

    let weld_eps = if tolerance_nanometers == 0 {
        1e-12
    } else {
        (tolerance_meters * 0.01).min(1e-7).max(1e-12)
    };

    let bounds_a = match extract_and_validate_topology(tris_a, weld_eps) {
        Ok(bounds) => bounds,
        Err(reason) => return GeometryEquivalenceOutcome::Uncertain { reason },
    };
    let bounds_b = match extract_and_validate_topology(tris_b, weld_eps) {
        Ok(bounds) => bounds,
        Err(reason) => return GeometryEquivalenceOutcome::Uncertain { reason },
    };

    let mut max_dev_m: f64 = 0.0;
    match (bounds_a.is_empty(), bounds_b.is_empty()) {
        (true, true) => {}
        (true, false) => {
            let total_len: f64 = bounds_b.iter().map(|s| s.length()).sum();
            if total_len > tolerance_meters {
                return GeometryEquivalenceOutcome::Changed {
                    reason: "mesh boundary topology differs between closed and open surface"
                        .to_owned(),
                    observed_deviation_nanometers: None,
                };
            }
            return GeometryEquivalenceOutcome::Uncertain {
                reason: "mesh has sub-tolerance open boundary against closed surface".to_owned(),
            };
        }
        (false, true) => {
            let total_len: f64 = bounds_a.iter().map(|s| s.length()).sum();
            if total_len > tolerance_meters {
                return GeometryEquivalenceOutcome::Changed {
                    reason: "mesh boundary topology differs between open and closed surface"
                        .to_owned(),
                    observed_deviation_nanometers: None,
                };
            }
            return GeometryEquivalenceOutcome::Uncertain {
                reason: "mesh has sub-tolerance open boundary against closed surface".to_owned(),
            };
        }
        (false, false) => {
            match verify_segment_sets_equivalent(&bounds_a, &bounds_b, tolerance_meters) {
                SegmentSetEquivalence::Equivalent {
                    max_deviation_meters,
                } => {
                    max_dev_m = max_dev_m.max(max_deviation_meters);
                }
                SegmentSetEquivalence::Changed {
                    reason,
                    observed_deviation_meters,
                } => {
                    return GeometryEquivalenceOutcome::Changed {
                        reason: format!("mesh boundary or hole loop differs: {reason}"),
                        observed_deviation_nanometers: observed_deviation_meters
                            .map(meters_to_nanometers_changed),
                    };
                }
                SegmentSetEquivalence::Uncertain { reason } => {
                    return GeometryEquivalenceOutcome::Uncertain { reason };
                }
            }
        }
    }

    let aabbs_a: Vec<Aabb3> = tris_a.iter().map(|t| t.aabb).collect();
    let aabbs_b: Vec<Aabb3> = tris_b.iter().map(|t| t.aabb).collect();
    let grid_a = SpatialHashGrid::build(&aabbs_a, tolerance_meters);
    let grid_b = SpatialHashGrid::build(&aabbs_b, tolerance_meters);

    let dev_ab = match verify_mesh_covered_by(tris_a, tris_b, &grid_b, tolerance_meters) {
        Ok(dev) => dev,
        Err(outcome) => return outcome,
    };
    let dev_ba = match verify_mesh_covered_by(tris_b, tris_a, &grid_a, tolerance_meters) {
        Ok(dev) => dev,
        Err(outcome) => return outcome,
    };

    max_dev_m = max_dev_m.max(dev_ab).max(dev_ba);
    GeometryEquivalenceOutcome::ProvenEquivalent {
        method: GeometryEquivalenceMethod::BidirectionalSurfaceEquivalence,
        max_observed_deviation_nanometers: meters_to_nanometers_clamped(
            max_dev_m,
            tolerance_nanometers,
        ),
    }
}

fn verify_mesh_covered_by(
    source_tris: &[Triangle3],
    target_tris: &[Triangle3],
    target_grid: &SpatialHashGrid,
    tolerance_meters: f64,
) -> Result<f64, GeometryEquivalenceOutcome> {
    let eff_tol_sq = effective_tol_sq(tolerance_meters);
    let mut point_cands = Vec::new();
    let mut tri_cands = Vec::new();
    let mut compatible_cands = Vec::new();
    let mut stack: Vec<[Vec3; 3]> = Vec::new();
    let mut nodes_used: usize = 0;
    let mut max_dev_m: f64 = 0.0;

    for &tri in source_tris {
        let centroid = tri.centroid();
        let d_a = check_point_against_compatible(
            tri.a,
            tri.normal,
            target_tris,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        )?;
        let d_b = check_point_against_compatible(
            tri.b,
            tri.normal,
            target_tris,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        )?;
        let d_c = check_point_against_compatible(
            tri.c,
            tri.normal,
            target_tris,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        )?;
        let d_centroid = check_point_against_compatible(
            centroid,
            tri.normal,
            target_tris,
            target_grid,
            eff_tol_sq,
            &mut point_cands,
        )?;
        max_dev_m = max_dev_m.max(d_a).max(d_b).max(d_c).max(d_centroid);

        // Shortcut B: 1-Lipschitz ball certificate.
        if d_centroid + tri.max_vertex_to_centroid_radius() <= tolerance_meters {
            continue;
        }

        target_grid.query_aabb(tri.aabb.inflated(tolerance_meters), &mut tri_cands);
        compatible_cands.clear();
        for &idx in &tri_cands {
            if tri.normal.dot(target_tris[idx].normal) > 0.0 {
                compatible_cands.push(idx);
            }
        }

        // Shortcut A: single-triangle convex certificate.
        if single_triangle_covers(
            [tri.a, tri.b, tri.c],
            target_tris,
            &compatible_cands,
            eff_tol_sq,
        ) {
            continue;
        }

        // Shortcut C: exact 2D planar convex triangle subtraction.
        if let Some(uncovered_witness) = try_planar_triangle_subtraction(
            tri,
            target_tris,
            &compatible_cands,
            tolerance_meters,
            eff_tol_sq,
            &mut max_dev_m,
        ) {
            let d_w = check_point_against_compatible(
                uncovered_witness,
                tri.normal,
                target_tris,
                target_grid,
                eff_tol_sq,
                &mut point_cands,
            )?;
            max_dev_m = max_dev_m.max(d_w);
        } else {
            continue;
        }

        // Fallback: bounded adaptive 4-way midpoint subdivision.
        stack.clear();
        stack.push([tri.a, tri.b, tri.c]);
        while let Some([p0, p1, p2]) = stack.pop() {
            let sub_centroid = p0.add(p1).add(p2).scale(1.0 / 3.0);
            let d_sub = check_point_against_compatible(
                sub_centroid,
                tri.normal,
                target_tris,
                target_grid,
                eff_tol_sq,
                &mut point_cands,
            )?;
            max_dev_m = max_dev_m.max(d_sub);

            let radius = p0
                .distance(sub_centroid)
                .max(p1.distance(sub_centroid))
                .max(p2.distance(sub_centroid));
            if d_sub + radius <= tolerance_meters {
                continue;
            }
            if single_triangle_covers([p0, p1, p2], target_tris, &compatible_cands, eff_tol_sq) {
                continue;
            }
            if nodes_used + 4 > MAX_SUBDIVISION_NODES {
                return Err(GeometryEquivalenceOutcome::Uncertain {
                    reason: "mesh surface equivalence exceeded adaptive subdivision budget"
                        .to_owned(),
                });
            }

            let m01 = p0.add(p1).scale(0.5);
            let m12 = p1.add(p2).scale(0.5);
            let m20 = p2.add(p0).scale(0.5);
            for midpoint in [m01, m12, m20] {
                let d_m = check_point_against_compatible(
                    midpoint,
                    tri.normal,
                    target_tris,
                    target_grid,
                    eff_tol_sq,
                    &mut point_cands,
                )?;
                max_dev_m = max_dev_m.max(d_m);
            }

            nodes_used += 4;
            stack.push([p0, m01, m20]);
            stack.push([m01, p1, m12]);
            stack.push([m20, m12, p2]);
            stack.push([m01, m12, m20]);
        }
    }

    Ok(max_dev_m)
}

fn check_point_against_compatible(
    point: Vec3,
    source_normal: Vec3,
    target_tris: &[Triangle3],
    target_grid: &SpatialHashGrid,
    eff_tol_sq: f64,
    cand_buf: &mut Vec<usize>,
) -> Result<f64, GeometryEquivalenceOutcome> {
    target_grid.query_point(point, cand_buf);
    let mut best_sq = f64::INFINITY;
    for &idx in cand_buf.iter() {
        let s = target_tris[idx];
        if source_normal.dot(s.normal) <= 0.0 {
            continue;
        }
        let d_sq = point_to_triangle_distance_sq(point, s.a, s.b, s.c);
        if d_sq < best_sq {
            best_sq = d_sq;
        }
    }
    if best_sq <= eff_tol_sq {
        return Ok(best_sq.sqrt());
    }

    // Exact scan verifies true distance even if grid quantization missed a boundary cell.
    let mut exact_sq = best_sq;
    let mut found_compatible = best_sq.is_finite();
    for s in target_tris {
        if source_normal.dot(s.normal) <= 0.0 {
            continue;
        }
        found_compatible = true;
        let d_sq = point_to_triangle_distance_sq(point, s.a, s.b, s.c);
        if d_sq < exact_sq {
            exact_sq = d_sq;
        }
    }
    if exact_sq <= eff_tol_sq {
        return Ok(exact_sq.sqrt());
    }

    let observed = found_compatible.then(|| meters_to_nanometers_changed(exact_sq.sqrt()));
    Err(GeometryEquivalenceOutcome::Changed {
        reason: if found_compatible {
            "mesh surface deviates beyond tolerance".to_owned()
        } else {
            "mesh has no orientation-compatible target surface".to_owned()
        },
        observed_deviation_nanometers: observed,
    })
}

fn single_triangle_covers(
    verts: [Vec3; 3],
    target_tris: &[Triangle3],
    compatible_candidates: &[usize],
    eff_tol_sq: f64,
) -> bool {
    compatible_candidates.iter().any(|&idx| {
        let s = target_tris[idx];
        point_to_triangle_distance_sq(verts[0], s.a, s.b, s.c) <= eff_tol_sq
            && point_to_triangle_distance_sq(verts[1], s.a, s.b, s.c) <= eff_tol_sq
            && point_to_triangle_distance_sq(verts[2], s.a, s.b, s.c) <= eff_tol_sq
    })
}

/// Attempts exact 2D planar convex subtraction of coplanar compatible target triangles
/// from `tri`.
///
/// Returns `None` when `tri` is completely proven covered, or `Some(centroid_3d)` of
/// the largest remaining uncovered convex polygon for fast witness testing.
fn try_planar_triangle_subtraction(
    tri: Triangle3,
    target_tris: &[Triangle3],
    compatible_candidates: &[usize],
    tolerance_meters: f64,
    eff_tol_sq: f64,
    max_dev_m: &mut f64,
) -> Option<Vec3> {
    let origin = tri.a;
    let (u_axis, v_axis) = orthonormal_basis(tri.normal);
    let project = |p: Vec3| -> Vec2 {
        let rel = p.sub(origin);
        Vec2::new(rel.dot(u_axis), rel.dot(v_axis))
    };
    let lift = |q: Vec2| -> Vec3 { origin.add(u_axis.scale(q.x)).add(v_axis.scale(q.y)) };

    let mut base_poly = vec![project(tri.a), project(tri.b), project(tri.c)];
    if polygon_signed_area_2d(&base_poly) < 0.0 {
        base_poly.reverse();
    }
    let mut uncovered: Vec<Vec<Vec2>> = vec![base_poly];
    let plane_tol = tolerance_meters.max(1e-12);

    for &idx in compatible_candidates {
        if uncovered.is_empty() {
            return None;
        }
        let s = target_tris[idx];
        if tri.normal.dot(s.normal) < COPLANAR_NORMAL_DOT_MIN {
            continue;
        }
        if (s.a.sub(origin).dot(tri.normal)).abs() > plane_tol
            || (s.b.sub(origin).dot(tri.normal)).abs() > plane_tol
            || (s.c.sub(origin).dot(tri.normal)).abs() > plane_tol
        {
            continue;
        }

        let mut s_2d = [project(s.a), project(s.b), project(s.c)];
        let s_cross = s_2d[1].sub(s_2d[0]).cross(s_2d[2].sub(s_2d[0]));
        if s_cross.abs() <= 2.0 * MIN_TRIANGLE_AREA_SQ_METERS {
            continue;
        }
        if s_cross < 0.0 {
            s_2d.swap(1, 2);
        }

        let mut next_uncovered: Vec<Vec<Vec2>> = Vec::with_capacity(uncovered.len());
        let mut fragmented = false;

        for poly in uncovered {
            let inter = clip_convex_poly_by_triangle(&poly, s_2d);
            if inter.len() < 3 || polygon_signed_area_2d(&inter) <= MIN_TRIANGLE_AREA_SQ_METERS {
                next_uncovered.push(poly);
                continue;
            }

            let mut inter_max_dev = 0.0_f64;
            let mut inter_covered = true;
            for &q in &inter {
                let q_3d = lift(q);
                let d_sq = point_to_triangle_distance_sq(q_3d, s.a, s.b, s.c);
                if d_sq > eff_tol_sq {
                    inter_covered = false;
                    break;
                }
                inter_max_dev = inter_max_dev.max(d_sq.sqrt());
            }

            if !inter_covered {
                next_uncovered.push(poly);
                continue;
            }

            *max_dev_m = max_dev_m.max(inter_max_dev);

            let mut remaining = poly;
            for edge_idx in 0..3 {
                let e0 = s_2d[edge_idx];
                let e1 = s_2d[(edge_idx + 1) % 3];
                let outside = clip_convex_poly_halfplane(&remaining, e0, e1, false);
                if outside.len() >= 3
                    && polygon_signed_area_2d(&outside) > MIN_TRIANGLE_AREA_SQ_METERS
                {
                    next_uncovered.push(outside);
                }
                remaining = clip_convex_poly_halfplane(&remaining, e0, e1, true);
                if remaining.len() < 3 {
                    break;
                }
            }

            if next_uncovered.len() > MAX_UNCOVERED_POLYGONS {
                fragmented = true;
                break;
            }
        }

        if fragmented {
            return Some(tri.centroid());
        }
        uncovered = next_uncovered;
    }

    let mut total_area = 0.0;
    let mut largest_area = 0.0;
    let mut largest_idx: Option<usize> = None;
    for (i, poly) in uncovered.iter().enumerate() {
        let area = polygon_signed_area_2d(poly).max(0.0);
        total_area += area;
        if area > largest_area {
            largest_area = area;
            largest_idx = Some(i);
        }
    }

    if total_area <= MIN_TRIANGLE_AREA_SQ_METERS {
        None
    } else {
        let poly = &uncovered[largest_idx?];
        let mut cx = 0.0;
        let mut cy = 0.0;
        for &p in poly {
            cx += p.x;
            cy += p.y;
        }
        let inv = 1.0 / (poly.len() as f64);
        Some(lift(Vec2::new(cx * inv, cy * inv)))
    }
}

fn clip_convex_poly_by_triangle(poly: &[Vec2], tri: [Vec2; 3]) -> Vec<Vec2> {
    let mut current = poly.to_vec();
    for edge_idx in 0..3 {
        if current.len() < 3 {
            break;
        }
        let e0 = tri[edge_idx];
        let e1 = tri[(edge_idx + 1) % 3];
        current = clip_convex_poly_halfplane(&current, e0, e1, true);
    }
    current
}

fn clip_convex_poly_halfplane(
    poly: &[Vec2],
    edge_start: Vec2,
    edge_end: Vec2,
    keep_inside: bool,
) -> Vec<Vec2> {
    if poly.is_empty() {
        return Vec::new();
    }
    let edge = edge_end.sub(edge_start);
    let eps = 1e-13 * edge.length_sq().sqrt().max(1.0);
    let eval = |p: Vec2| -> f64 {
        let s = edge.cross(p.sub(edge_start));
        if keep_inside { s } else { -s }
    };

    let mut out = Vec::with_capacity(poly.len() + 1);
    let mut prev = poly[poly.len() - 1];
    let mut v_prev = eval(prev);

    for &curr in poly {
        let v_curr = eval(curr);
        let in_prev = v_prev >= -eps;
        let in_curr = v_curr >= -eps;

        if in_prev && in_curr {
            push_dedup_2d(&mut out, curr);
        } else if in_prev && !in_curr {
            let denom = v_prev - v_curr;
            if denom.abs() > 1e-30 {
                let t = (v_prev / denom).clamp(0.0, 1.0);
                push_dedup_2d(&mut out, lerp_2d(prev, curr, t));
            }
        } else if !in_prev && in_curr {
            let denom = v_prev - v_curr;
            if denom.abs() > 1e-30 {
                let t = (v_prev / denom).clamp(0.0, 1.0);
                push_dedup_2d(&mut out, lerp_2d(prev, curr, t));
            }
            push_dedup_2d(&mut out, curr);
        }

        prev = curr;
        v_prev = v_curr;
    }

    if out.len() >= 2 && out[0].sub(out[out.len() - 1]).length_sq() <= 1e-24 {
        out.pop();
    }
    out
}

fn push_dedup_2d(out: &mut Vec<Vec2>, point: Vec2) {
    if let Some(&last) = out.last()
        && last.sub(point).length_sq() <= 1e-24
    {
        return;
    }
    out.push(point);
}

fn lerp_2d(a: Vec2, b: Vec2, t: f64) -> Vec2 {
    Vec2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}
