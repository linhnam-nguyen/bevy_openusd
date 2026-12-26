//! Manifold edge validation, T-junction seam cancellation, and boundary extraction.

use std::collections::{BTreeSet, HashMap};

use super::super::spatial::{
    Aabb3, Segment3, SpatialHashGrid, Triangle3, Vec3, VertexWelder, point_to_segment_distance_sq,
};

/// Validates manifold/consistent-orientation edge topology, cancels geometric
/// T-junction seams, and returns the true outer/hole boundary segments.
pub(super) fn extract_and_validate_topology(
    triangles: &[Triangle3],
    weld_eps: f64,
) -> Result<Vec<Segment3>, String> {
    let mut welder = VertexWelder::new(weld_eps);
    let mut edge_counts: HashMap<(usize, usize), (u32, u32)> = HashMap::new();

    for tri in triangles {
        let v0 = welder.weld(tri.a);
        let v1 = welder.weld(tri.b);
        let v2 = welder.weld(tri.c);
        if v0 == v1 || v1 == v2 || v2 == v0 {
            return Err("mesh contains degenerate edge after vertex welding".to_owned());
        }
        for (u, v) in [(v0, v1), (v1, v2), (v2, v0)] {
            record_directed_edge(&mut edge_counts, u, v);
        }
    }

    let mut unmatched_edges: Vec<(usize, usize)> = Vec::new();
    for (&(low, high), &(fwd, bwd)) in &edge_counts {
        if fwd + bwd > 2 || fwd >= 2 || bwd >= 2 {
            return Err(
                "mesh has non-manifold or inconsistently oriented edge topology".to_owned(),
            );
        }
        if fwd == 1 && bwd == 0 {
            unmatched_edges.push((low, high));
        } else if fwd == 0 && bwd == 1 {
            unmatched_edges.push((high, low));
        }
    }

    if unmatched_edges.is_empty() {
        return Ok(Vec::new());
    }

    // Split unmatched half-edges at collinear T-junction vertices so valid
    // interior T-junction seams cancel cleanly while true boundaries remain.
    let reps = welder.reps();
    let mut boundary_vertex_ids: BTreeSet<usize> = BTreeSet::new();
    for &(u, v) in &unmatched_edges {
        boundary_vertex_ids.insert(u);
        boundary_vertex_ids.insert(v);
    }
    let b_verts: Vec<(usize, Vec3)> = boundary_vertex_ids
        .into_iter()
        .map(|id| (id, reps[id]))
        .collect();
    let vert_aabbs: Vec<Aabb3> = b_verts.iter().map(|&(_, p)| Aabb3::from_point(p)).collect();
    let vert_grid = SpatialHashGrid::build(&vert_aabbs, weld_eps);
    let weld_eps_sq = weld_eps * weld_eps;

    let mut split_edge_counts: HashMap<(usize, usize), (u32, u32)> = HashMap::new();
    let mut cand_verts = Vec::new();
    let mut splits: Vec<(f64, usize)> = Vec::new();

    for &(u, v) in &unmatched_edges {
        let pa = reps[u];
        let pb = reps[v];
        let seg_vec = pb.sub(pa);
        let len_sq = seg_vec.length_sq();
        let len = len_sq.sqrt();
        if len <= weld_eps {
            record_directed_edge(&mut split_edge_counts, u, v);
            continue;
        }

        let mut edge_aabb = Aabb3::from_point(pa);
        edge_aabb.expand_point(pb);
        vert_grid.query_aabb(edge_aabb.inflated(weld_eps), &mut cand_verts);

        splits.clear();
        let t_margin = (weld_eps / len).min(0.25);
        for &idx in &cand_verts {
            let (w_id, pw) = b_verts[idx];
            if w_id == u || w_id == v {
                continue;
            }
            if point_to_segment_distance_sq(pw, pa, pb) <= weld_eps_sq {
                let t = pw.sub(pa).dot(seg_vec) / len_sq;
                if t > t_margin && t < 1.0 - t_margin {
                    splits.push((t, w_id));
                }
            }
        }

        if splits.is_empty() {
            record_directed_edge(&mut split_edge_counts, u, v);
        } else {
            splits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut prev = u;
            for &(_, w_id) in &splits {
                if w_id != prev {
                    record_directed_edge(&mut split_edge_counts, prev, w_id);
                    prev = w_id;
                }
            }
            if prev != v {
                record_directed_edge(&mut split_edge_counts, prev, v);
            }
        }
    }

    let mut boundary_segments = Vec::new();
    for (&(low, high), &(fwd, bwd)) in &split_edge_counts {
        if fwd + bwd > 2 || fwd >= 2 || bwd >= 2 {
            return Err(
                "mesh has non-manifold or inconsistently oriented edge topology".to_owned(),
            );
        }
        if fwd + bwd == 1 {
            let (pa, pb) = if fwd == 1 {
                (reps[low], reps[high])
            } else {
                (reps[high], reps[low])
            };
            if let Some(seg) = Segment3::try_new(pa, pb, 1e-12) {
                boundary_segments.push(seg);
            }
        }
    }

    Ok(boundary_segments)
}

fn record_directed_edge(counts: &mut HashMap<(usize, usize), (u32, u32)>, u: usize, v: usize) {
    if u < v {
        counts.entry((u, v)).or_insert((0, 0)).0 += 1;
    } else {
        counts.entry((v, u)).or_insert((0, 0)).1 += 1;
    }
}
