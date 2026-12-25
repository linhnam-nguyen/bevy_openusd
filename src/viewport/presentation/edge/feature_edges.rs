//! Deterministic adjacency-based feature-edge extraction and per-view segment
//! budgeting for engineering CAD/BIM visualization.
//!
//! Classifies boundary, non-manifold, and dihedral crease edges while
//! suppressing smooth coplanar triangulation diagonals. Existing triangle
//! wireframe presentation remains independent and untouched.

use std::collections::BTreeMap;

use bevy::asset::RenderAssetUsages;
use bevy::math::Vec3;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology, VertexAttributeValues};

const DEFAULT_MAX_EDGE_SEGMENTS: usize = 250_000;
const DEFAULT_FADE_START_RATIO: f32 = 0.75;
const DEFAULT_HYSTERESIS_MARGIN_RATIO: f32 = 0.05;
const MIN_FADE_ALPHA: f32 = 0.35;
const COPLANAR_DOT_EPSILON: f32 = 1.0e-5;
const MIN_TRIANGLE_CROSS_LEN_SQ: f32 = 1.0e-24;

/// Geometric classification of an extracted engineering feature edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum FeatureEdgeKind {
    Boundary,
    NonManifold,
    Crease,
}

/// Deterministic feature-edge segment referencing source mesh vertex indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FeatureEdgeSegment {
    pub(super) start: u32,
    pub(super) end: u32,
    pub(super) kind: FeatureEdgeKind,
}

/// Result of extracting engineering feature edges from a triangle mesh.
#[derive(Debug, Clone)]
pub(super) struct ExtractedFeatureEdges {
    pub(super) segments: Vec<FeatureEdgeSegment>,
    pub(super) boundary_count: usize,
    pub(super) non_manifold_count: usize,
    pub(super) crease_count: usize,
    pub(super) mesh: Mesh,
}

struct EdgeAdjacency {
    representative: (u32, u32),
    faces: Vec<(Vec3, bool)>,
}

struct UniqueFace {
    vertices: [u32; 3],
    pos_ids: [u32; 3],
    normal: Vec3,
    double_sided: bool,
}

/// Extracts deterministic feature edges from a triangle mesh using geometric
/// position adjacency so hard-normal / split-UV CAD meshes do not spuriously
/// emit coplanar triangulation diagonals as boundary edges.
#[must_use]
pub(super) fn extract_feature_edges(
    source: &Mesh,
    crease_angle_deg: u8,
) -> Option<ExtractedFeatureEdges> {
    let VertexAttributeValues::Float32x3(positions) = source.attribute(Mesh::ATTRIBUTE_POSITION)?
    else {
        return None;
    };
    if positions.is_empty() || !positions.iter().flatten().all(|value| value.is_finite()) {
        return None;
    }

    let indices: Vec<u32> = match source.indices() {
        Some(Indices::U16(values)) => values.iter().map(|&idx| u32::from(idx)).collect(),
        Some(Indices::U32(values)) => values.clone(),
        None => (0..positions.len() as u32).collect(),
    };

    let triangles: Vec<[u32; 3]> = match source.primitive_topology() {
        PrimitiveTopology::TriangleList => indices
            .chunks_exact(3)
            .map(|tri| [tri[0], tri[1], tri[2]])
            .collect(),
        PrimitiveTopology::TriangleStrip => indices
            .windows(3)
            .enumerate()
            .map(|(idx, tri)| {
                if idx.is_multiple_of(2) {
                    [tri[0], tri[1], tri[2]]
                } else {
                    [tri[0], tri[2], tri[1]]
                }
            })
            .collect(),
        _ => return None,
    };
    if triangles.is_empty() {
        return None;
    }

    let position_ids = canonical_position_ids(positions);
    let mut unique_faces: BTreeMap<[u32; 3], UniqueFace> = BTreeMap::new();

    for &[i0, i1, i2] in &triangles {
        let (Some(&p0), Some(&p1), Some(&p2)) = (
            positions.get(i0 as usize),
            positions.get(i1 as usize),
            positions.get(i2 as usize),
        ) else {
            continue;
        };
        let v0 = Vec3::from_array(p0);
        let v1 = Vec3::from_array(p1);
        let v2 = Vec3::from_array(p2);
        let cross = (v1 - v0).cross(v2 - v0);
        let len_sq = cross.length_squared();
        if !len_sq.is_finite() || len_sq <= MIN_TRIANGLE_CROSS_LEN_SQ {
            continue;
        }
        let normal = cross / len_sq.sqrt();

        let pos_ids = [
            position_ids[i0 as usize],
            position_ids[i1 as usize],
            position_ids[i2 as usize],
        ];
        if pos_ids[0] == pos_ids[1] || pos_ids[1] == pos_ids[2] || pos_ids[2] == pos_ids[0] {
            continue;
        }
        let mut face_key = pos_ids;
        face_key.sort_unstable();
        // Deduplicate coincident triangles (including opposite-wound twins on
        // double-sided thin plates) before edge classification so internal
        // triangulation diagonals are not promoted to non-manifold edges.
        if let Some(existing) = unique_faces.get_mut(&face_key) {
            if existing.normal.dot(normal) < 0.0 {
                existing.double_sided = true;
            }
            continue;
        }
        unique_faces.insert(
            face_key,
            UniqueFace {
                vertices: [i0, i1, i2],
                pos_ids,
                normal,
                double_sided: false,
            },
        );
    }

    let mut adjacency: BTreeMap<(u32, u32), EdgeAdjacency> = BTreeMap::new();
    for face in unique_faces.values() {
        let [i0, i1, i2] = face.vertices;
        let [p0, p1, p2] = face.pos_ids;
        for ((u, v), (pu, pv)) in [
            ((i0, i1), (p0, p1)),
            ((i1, i2), (p1, p2)),
            ((i2, i0), (p2, p0)),
        ] {
            let key = if pu < pv { (pu, pv) } else { (pv, pu) };
            let representative = if u < v { (u, v) } else { (v, u) };
            let entry = adjacency.entry(key).or_insert_with(|| EdgeAdjacency {
                representative,
                faces: Vec::with_capacity(2),
            });
            entry.faces.push((face.normal, face.double_sided));
        }
    }

    let cos_threshold = f32::from(crease_angle_deg).to_radians().cos();
    let mut segments = Vec::new();

    for edge in adjacency.into_values() {
        let Some(kind) = classify_edge(&edge.faces, cos_threshold) else {
            continue;
        };
        segments.push(FeatureEdgeSegment {
            start: edge.representative.0,
            end: edge.representative.1,
            kind,
        });
    }

    if segments.is_empty() {
        return None;
    }

    let mut boundary_count = 0usize;
    let mut non_manifold_count = 0usize;
    let mut crease_count = 0usize;
    for segment in &segments {
        match segment.kind {
            FeatureEdgeKind::Boundary => boundary_count += 1,
            FeatureEdgeKind::NonManifold => non_manifold_count += 1,
            FeatureEdgeKind::Crease => crease_count += 1,
        }
    }

    let mesh = build_line_list_mesh(positions, &segments);
    Some(ExtractedFeatureEdges {
        segments,
        boundary_count,
        non_manifold_count,
        crease_count,
        mesh,
    })
}

fn classify_edge(faces: &[(Vec3, bool)], cos_threshold: f32) -> Option<FeatureEdgeKind> {
    match faces.len() {
        0 => None,
        1 => Some(FeatureEdgeKind::Boundary),
        2 => {
            let raw_dot = faces[0].0.dot(faces[1].0).clamp(-1.0, 1.0);
            let dot = if faces[0].1 || faces[1].1 {
                raw_dot.abs()
            } else {
                raw_dot
            };
            if dot < cos_threshold - COPLANAR_DOT_EPSILON {
                Some(FeatureEdgeKind::Crease)
            } else {
                None
            }
        }
        _ => Some(FeatureEdgeKind::NonManifold),
    }
}

fn canonical_position_ids(positions: &[[f32; 3]]) -> Vec<u32> {
    let mut table: BTreeMap<[u32; 3], u32> = BTreeMap::new();
    let mut ids = Vec::with_capacity(positions.len());
    for position in positions {
        let key = position.map(|component| {
            if component == 0.0 {
                0.0f32.to_bits()
            } else {
                component.to_bits()
            }
        });
        let next_id = table.len() as u32;
        let id = *table.entry(key).or_insert(next_id);
        ids.push(id);
    }
    ids
}

fn build_line_list_mesh(positions: &[[f32; 3]], segments: &[FeatureEdgeSegment]) -> Mesh {
    let mut compact_positions = Vec::new();
    let mut vertex_remap: BTreeMap<u32, u32> = BTreeMap::new();
    let mut line_indices = Vec::with_capacity(segments.len().saturating_mul(2));

    for segment in segments {
        for vertex in [segment.start, segment.end] {
            let mapped = *vertex_remap.entry(vertex).or_insert_with(|| {
                let next = compact_positions.len() as u32;
                compact_positions.push(positions[vertex as usize]);
                next
            });
            line_indices.push(mapped);
        }
    }

    let mut edge_mesh = Mesh::new(
        PrimitiveTopology::LineList,
        RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
    );
    edge_mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, compact_positions);
    edge_mesh.insert_indices(Indices::U32(line_indices));
    edge_mesh
}

/// One candidate mesh overlay competing for the per-view edge segment budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EdgeOverlayCandidate {
    /// Stable deterministic tie-breaking key (e.g. entity index order).
    pub(super) stable_order: u64,
    /// Selected or hovered outlines are pinned ahead of background meshes.
    pub(super) pinned: bool,
    /// Smaller rank indicates higher visual priority.
    pub(super) priority_rank: u32,
    pub(super) segment_count: usize,
}

/// Result of applying [`EdgeSegmentBudget`] to a set of view candidates.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct EdgeBudgetAllocation {
    pub(super) admitted_indices: Vec<usize>,
    pub(super) allocated_segments: usize,
    pub(super) total_requested_segments: usize,
    pub(super) fade_alpha: f32,
    pub(super) grouped_outline_fallback: bool,
}

/// Bounded per-view segment budget with pinned-target priority, deterministic
/// tie-breaking, smooth fade, and hysteretic grouped-outline fallback.
#[derive(Debug, Clone)]
pub(in crate::viewport::presentation) struct EdgeSegmentBudget {
    max_segments: usize,
    fade_start_ratio: f32,
    hysteresis_margin_ratio: f32,
    in_fallback: bool,
}

impl Default for EdgeSegmentBudget {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_EDGE_SEGMENTS,
            DEFAULT_FADE_START_RATIO,
            DEFAULT_HYSTERESIS_MARGIN_RATIO,
        )
    }
}

impl EdgeSegmentBudget {
    #[must_use]
    pub(in crate::viewport::presentation) fn new(
        max_segments: usize,
        fade_start_ratio: f32,
        hysteresis_margin_ratio: f32,
    ) -> Self {
        Self {
            max_segments: max_segments.max(1),
            fade_start_ratio: fade_start_ratio.clamp(0.1, 0.99),
            hysteresis_margin_ratio: hysteresis_margin_ratio.clamp(0.01, 0.25),
            in_fallback: false,
        }
    }

    #[must_use]
    pub(super) fn effective_cap(&self, budget_scale: f32) -> usize {
        let clamped_scale = if budget_scale.is_finite() {
            budget_scale.clamp(0.1, 1.0)
        } else {
            1.0
        };
        ((self.max_segments as f32 * clamped_scale).round() as usize).max(1)
    }

    #[must_use]
    pub(super) fn is_in_fallback(&self) -> bool {
        self.in_fallback
    }

    #[must_use]
    pub(super) fn fade_alpha_for_total(
        &self,
        total_requested_segments: usize,
        budget_scale: f32,
    ) -> f32 {
        let effective_cap = self.effective_cap(budget_scale);
        let utilization = total_requested_segments as f32 / effective_cap as f32;
        if utilization <= self.fade_start_ratio {
            1.0
        } else if utilization >= 1.0 {
            MIN_FADE_ALPHA
        } else {
            let t = (utilization - self.fade_start_ratio) / (1.0 - self.fade_start_ratio);
            1.0 - t * (1.0 - MIN_FADE_ALPHA)
        }
    }

    /// Allocates edge overlay slots under `effective_cap = max_segments * scale`.
    pub(super) fn allocate(
        &mut self,
        candidates: &[EdgeOverlayCandidate],
        budget_scale: f32,
    ) -> EdgeBudgetAllocation {
        let effective_cap = self.effective_cap(budget_scale);
        let total_requested_segments: usize = candidates
            .iter()
            .map(|candidate| candidate.segment_count)
            .sum();

        let exit_threshold =
            ((effective_cap as f32) * (1.0 - self.hysteresis_margin_ratio)).floor() as usize;
        if total_requested_segments > effective_cap {
            self.in_fallback = true;
        } else if total_requested_segments <= exit_threshold {
            self.in_fallback = false;
        }

        let mut order: Vec<usize> = (0..candidates.len()).collect();
        order.sort_by(|&left_idx, &right_idx| {
            let left = &candidates[left_idx];
            let right = &candidates[right_idx];
            right
                .pinned
                .cmp(&left.pinned)
                .then_with(|| left.priority_rank.cmp(&right.priority_rank))
                .then_with(|| left.stable_order.cmp(&right.stable_order))
        });

        let mut admitted_indices = Vec::new();
        let mut allocated_segments = 0usize;

        for idx in order {
            let candidate = &candidates[idx];
            if self.in_fallback && !candidate.pinned {
                continue;
            }
            if allocated_segments.saturating_add(candidate.segment_count) <= effective_cap {
                allocated_segments = allocated_segments.saturating_add(candidate.segment_count);
                admitted_indices.push(idx);
            } else if candidate.pinned && admitted_indices.is_empty() {
                // Always retain at least the highest-priority pinned outline
                // even if a single selected mesh exceeds the soft cap.
                allocated_segments = allocated_segments.saturating_add(candidate.segment_count);
                admitted_indices.push(idx);
            }
        }

        let fade_alpha = self.fade_alpha_for_total(total_requested_segments, budget_scale);

        EdgeBudgetAllocation {
            admitted_indices,
            allocated_segments,
            total_requested_segments,
            fade_alpha,
            grouped_outline_fallback: self.in_fallback,
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/rendering/presentation/feature_edges_tests.rs"]
mod tests;
