//! Authored UsdGeomMesh decoding and planar ear-clipping triangulation.

use std::collections::BTreeSet;

use super::super::normalize::{
    SliceView, decode_exact_usize_array, decode_points_meters, decode_token,
};
use super::super::spatial::{Aabb3, Triangle3, Vec2, Vec3, orthonormal_basis};

const MAX_EQUIVALENCE_TRIANGLES: usize = 50_000;
const MIN_PLANARITY_TOLERANCE_METERS: f64 = 1e-12;
pub(super) const MIN_TRIANGLE_AREA_SQ_METERS: f64 = 1e-18;

pub(super) struct DecodedMeshFaces {
    pub(super) faces: Vec<Vec<Vec3>>,
    pub(super) aabb: Option<Aabb3>,
}

pub(super) fn decode_mesh_faces(
    view: &SliceView<'_>,
    meters_per_unit: f64,
) -> Result<DecodedMeshFaces, String> {
    let points_val = view
        .attr_value("points")
        .ok_or_else(|| "mesh is missing required 'points' attribute".to_owned())?;
    let counts_val = view
        .attr_value("faceVertexCounts")
        .ok_or_else(|| "mesh is missing required 'faceVertexCounts' attribute".to_owned())?;
    let indices_val = view
        .attr_value("faceVertexIndices")
        .ok_or_else(|| "mesh is missing required 'faceVertexIndices' attribute".to_owned())?;

    let points = decode_points_meters(points_val, meters_per_unit)?;
    let counts = decode_exact_usize_array(counts_val, "faceVertexCounts")?;
    let indices = decode_exact_usize_array(indices_val, "faceVertexIndices")?;

    let mut total_indices: usize = 0;
    for &count in &counts {
        if count < 3 {
            return Err(format!(
                "mesh faceVertexCounts contains face with {count} < 3 vertices"
            ));
        }
        total_indices = total_indices
            .checked_add(count)
            .ok_or_else(|| "mesh faceVertexCounts sum overflowed usize".to_owned())?;
    }
    if total_indices != indices.len() {
        return Err(format!(
            "mesh faceVertexCounts sum {total_indices} does not match faceVertexIndices length {}",
            indices.len()
        ));
    }
    for &idx in &indices {
        if idx >= points.len() {
            return Err(format!(
                "mesh faceVertexIndices contains out-of-range vertex index {idx} for {} points",
                points.len()
            ));
        }
    }

    let mut holes: BTreeSet<usize> = BTreeSet::new();
    if let Some(holes_val) = view.attr_value("holeIndices") {
        let hole_list = decode_exact_usize_array(holes_val, "holeIndices")?;
        for hole_idx in hole_list {
            if hole_idx >= counts.len() {
                return Err(format!(
                    "mesh holeIndices contains out-of-range face index {hole_idx} for {} faces",
                    counts.len()
                ));
            }
            holes.insert(hole_idx);
        }
    }

    let left_handed = match view.attr_value("orientation") {
        None => false,
        Some(val) => match decode_token(val) {
            Some("rightHanded") => false,
            Some("leftHanded") => true,
            _ => return Err("mesh orientation attribute has unrecognized value".to_owned()),
        },
    };

    let mut faces = Vec::with_capacity(counts.len().saturating_sub(holes.len()));
    let mut aabb: Option<Aabb3> = None;
    let mut offset = 0;

    for (face_idx, count) in counts.into_iter().enumerate() {
        let face_slice = &indices[offset..offset + count];
        offset += count;
        if holes.contains(&face_idx) {
            continue;
        }
        let mut ring = Vec::with_capacity(count);
        for &vertex_idx in face_slice {
            let pt = points[vertex_idx];
            match &mut aabb {
                Some(box3) => box3.expand_point(pt),
                None => aabb = Some(Aabb3::from_point(pt)),
            }
            ring.push(pt);
        }
        if left_handed {
            ring.reverse();
        }
        faces.push(ring);
    }

    Ok(DecodedMeshFaces { faces, aabb })
}

pub(super) fn triangulate_faces(
    faces: &[Vec<Vec3>],
    tolerance_meters: f64,
) -> Result<Vec<Triangle3>, String> {
    let mut total_tris: usize = 0;
    for face in faces {
        total_tris = total_tris
            .checked_add(face.len().saturating_sub(2))
            .ok_or_else(|| "mesh triangle count overflowed usize".to_owned())?;
        if total_tris > MAX_EQUIVALENCE_TRIANGLES {
            return Err(format!(
                "mesh triangle count exceeds equivalence budget of {MAX_EQUIVALENCE_TRIANGLES}"
            ));
        }
    }

    let planar_tol = (tolerance_meters * 0.1).max(MIN_PLANARITY_TOLERANCE_METERS);
    let mut triangles = Vec::with_capacity(total_tris);

    for face in faces {
        if face.len() == 3 {
            let tri = Triangle3::try_new(face[0], face[1], face[2], MIN_TRIANGLE_AREA_SQ_METERS)
                .ok_or_else(|| "mesh contains degenerate zero-area face".to_owned())?;
            triangles.push(tri);
        } else {
            triangulate_polygon_ear_clipping(face, planar_tol, &mut triangles)?;
        }
    }

    Ok(triangles)
}

pub(super) fn polygon_signed_area_2d(poly: &[Vec2]) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        sum += a.cross(b);
    }
    0.5 * sum
}

fn triangulate_polygon_ear_clipping(
    face: &[Vec3],
    planar_tol: f64,
    out: &mut Vec<Triangle3>,
) -> Result<(), String> {
    let n = face.len();
    let mut newell = Vec3::new(0.0, 0.0, 0.0);
    let mut centroid = Vec3::new(0.0, 0.0, 0.0);
    for i in 0..n {
        let curr = face[i];
        let next = face[(i + 1) % n];
        newell.x += (curr.y - next.y) * (curr.z + next.z);
        newell.y += (curr.z - next.z) * (curr.x + next.x);
        newell.z += (curr.x - next.x) * (curr.y + next.y);
        centroid = centroid.add(curr);
    }
    centroid = centroid.scale(1.0 / (n as f64));

    let double_area = newell.length();
    if !double_area.is_finite() || double_area <= 2.0 * MIN_TRIANGLE_AREA_SQ_METERS {
        return Err("mesh contains degenerate zero-area polygon face".to_owned());
    }
    let normal = newell.scale(1.0 / double_area);

    for &v in face {
        let plane_dist = v.sub(centroid).dot(normal).abs();
        if !plane_dist.is_finite() || plane_dist > planar_tol {
            return Err("mesh contains non-planar polygon face".to_owned());
        }
    }

    let (u_axis, v_axis) = orthonormal_basis(normal);
    let mut pts_2d: Vec<Vec2> = Vec::with_capacity(n);
    for &v in face {
        let rel = v.sub(centroid);
        pts_2d.push(Vec2::new(rel.dot(u_axis), rel.dot(v_axis)));
    }

    let signed_area = polygon_signed_area_2d(&pts_2d);
    if !signed_area.is_finite() || signed_area <= MIN_TRIANGLE_AREA_SQ_METERS {
        return Err("mesh contains degenerate or inverted polygon face".to_owned());
    }

    for i in 0..n {
        let next = (i + 1) % n;
        if pts_2d[next].sub(pts_2d[i]).length_sq() <= 1e-24 {
            return Err("mesh polygon contains duplicate consecutive vertices".to_owned());
        }
    }

    if has_self_intersection_2d(&pts_2d) {
        return Err("mesh contains self-intersecting polygon face".to_owned());
    }

    let mut remaining: Vec<usize> = (0..n).collect();
    while remaining.len() > 3 {
        let m = remaining.len();
        let mut clipped_pos: Option<usize> = None;

        for pos in 0..m {
            let i_prev = remaining[(pos + m - 1) % m];
            let i_curr = remaining[pos];
            let i_next = remaining[(pos + 1) % m];

            let a = pts_2d[i_prev];
            let b = pts_2d[i_curr];
            let c = pts_2d[i_next];

            let cross = b.sub(a).cross(c.sub(b));
            if cross <= 1e-15 {
                continue;
            }

            let mut contains_other = false;
            for &idx in &remaining {
                if idx == i_prev || idx == i_curr || idx == i_next {
                    continue;
                }
                if point_in_triangle_2d_inclusive(pts_2d[idx], a, b, c) {
                    contains_other = true;
                    break;
                }
            }
            if contains_other {
                continue;
            }

            let tri = Triangle3::try_new(
                face[i_prev],
                face[i_curr],
                face[i_next],
                MIN_TRIANGLE_AREA_SQ_METERS,
            )
            .ok_or_else(|| "mesh contains degenerate zero-area face".to_owned())?;
            out.push(tri);
            clipped_pos = Some(pos);
            break;
        }

        let Some(pos) = clipped_pos else {
            return Err("polygon face failed ear-clipping triangulation".to_owned());
        };
        remaining.remove(pos);
    }

    let tri = Triangle3::try_new(
        face[remaining[0]],
        face[remaining[1]],
        face[remaining[2]],
        MIN_TRIANGLE_AREA_SQ_METERS,
    )
    .ok_or_else(|| "mesh contains degenerate zero-area face".to_owned())?;
    out.push(tri);
    Ok(())
}

fn point_in_triangle_2d_inclusive(point: Vec2, a: Vec2, b: Vec2, c: Vec2) -> bool {
    let area2 = b.sub(a).cross(c.sub(a)).abs();
    let eps = 1e-12 * area2.max(1.0);
    let c1 = b.sub(a).cross(point.sub(a));
    let c2 = c.sub(b).cross(point.sub(b));
    let c3 = a.sub(c).cross(point.sub(c));
    c1 >= -eps && c2 >= -eps && c3 >= -eps
}

fn has_self_intersection_2d(poly: &[Vec2]) -> bool {
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        for j in (i + 2)..n {
            if i == 0 && j == n - 1 {
                continue;
            }
            let c = poly[j];
            let d = poly[(j + 1) % n];
            if segments_intersect_2d(a, b, c, d) {
                return true;
            }
        }
    }
    false
}

fn segments_intersect_2d(a: Vec2, b: Vec2, c: Vec2, d: Vec2) -> bool {
    let scale = b.sub(a).length_sq().max(d.sub(c).length_sq()).max(1.0);
    let eps = 1e-12 * scale;
    let o1 = b.sub(a).cross(c.sub(a));
    let o2 = b.sub(a).cross(d.sub(a));
    let o3 = d.sub(c).cross(a.sub(c));
    let o4 = d.sub(c).cross(b.sub(c));

    if ((o1 > eps && o2 < -eps) || (o1 < -eps && o2 > eps))
        && ((o3 > eps && o4 < -eps) || (o3 < -eps && o4 > eps))
    {
        return true;
    }

    (o1.abs() <= eps && on_segment_2d(c, a, b))
        || (o2.abs() <= eps && on_segment_2d(d, a, b))
        || (o3.abs() <= eps && on_segment_2d(a, c, d))
        || (o4.abs() <= eps && on_segment_2d(b, c, d))
}

fn on_segment_2d(p: Vec2, a: Vec2, b: Vec2) -> bool {
    let eps = 1e-12;
    p.x >= a.x.min(b.x) - eps
        && p.x <= a.x.max(b.x) + eps
        && p.y >= a.y.min(b.y) - eps
        && p.y <= a.y.max(b.y) + eps
}
