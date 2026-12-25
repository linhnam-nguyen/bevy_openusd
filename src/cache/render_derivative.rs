//! Render-only geometry derivative preparation using `meshopt`.
//!
//! Produces cache-friendly vertex/index reorderings and optional opaque
//! overdraw optimization without ever mutating canonical source geometry.
//! Every reordered triangle carries an exact reversible mapping back to its
//! canonical source triangle index, and unsupported or malformed meshes fall
//! back conservatively to `None`.

use std::collections::{BTreeMap, VecDeque};

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, Mesh, MeshVertexAttribute, PrimitiveTopology, VertexAttributeValues};
use meshopt::VertexDataAdapter;

/// Bounded in-memory scratch ceiling when hydrating render-only derivatives.
pub(crate) const MAX_IN_MEMORY_DERIVATIVE_BYTES: u64 = 64 * 1024 * 1024;

const OVERDRAW_THRESHOLD: f32 = 1.05;

const ALLOWED_STATIC_ATTRIBUTES: [MeshVertexAttribute; 6] = [
    Mesh::ATTRIBUTE_POSITION,
    Mesh::ATTRIBUTE_NORMAL,
    Mesh::ATTRIBUTE_UV_0,
    Mesh::ATTRIBUTE_UV_1,
    Mesh::ATTRIBUTE_TANGENT,
    Mesh::ATTRIBUTE_COLOR,
];

/// Overdraw optimization eligibility policy. Overdraw reordering is strictly
/// restricted to qualified opaque surfaces so alpha-blended draw order is never
/// disturbed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum OverdrawMode {
    #[default]
    Disabled,
    OpaqueQualified,
}

/// Output index element width selected after vertex-fetch compaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IndexWidth {
    U16,
    U32,
}

/// Guarded opt-in policy for render-only geometry derivative preparation.
/// Defaults to [`RenderDerivativePolicy::Disabled`] until qualified.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum RenderDerivativePolicy {
    #[default]
    Disabled,
    Enabled {
        overdraw: OverdrawMode,
    },
}

impl RenderDerivativePolicy {
    #[must_use]
    pub(crate) fn from_env() -> Self {
        let enabled =
            std::env::var_os("NEMETON_RENDER_DERIVATIVE_REORDER").is_some_and(|value| value == "1");
        if !enabled {
            return Self::Disabled;
        }
        let overdraw = if std::env::var_os("NEMETON_RENDER_DERIVATIVE_OVERDRAW")
            .is_some_and(|value| value == "1")
        {
            OverdrawMode::OpaqueQualified
        } else {
            OverdrawMode::Disabled
        };
        Self::Enabled { overdraw }
    }
}

/// Render-only optimized mesh verified against canonical source triangles.
#[derive(Clone, Debug, PartialEq)]
struct RenderDerivativeMesh {
    mesh: Mesh,
    index_width: IndexWidth,
    overdraw_mode: OverdrawMode,
    triangle_count: usize,
}

/// Applies the configured render-only geometry derivative policy to one
/// hydrated mesh within the remaining in-memory scratch budget.
///
/// Returns `mesh` unchanged when the policy is disabled, the remaining byte
/// budget is smaller than `byte_size`, or the mesh is ineligible for
/// render-only reordering.
#[must_use]
pub(crate) fn apply_render_derivative_policy(
    mesh: Mesh,
    blob_id: &str,
    byte_size: u64,
    policy: RenderDerivativePolicy,
    surface_overdraw: OverdrawMode,
    budget_remaining: &mut u64,
) -> Mesh {
    let RenderDerivativePolicy::Enabled { overdraw } = policy else {
        return mesh;
    };
    if byte_size > *budget_remaining {
        return mesh;
    }
    let effective_overdraw = match (overdraw, surface_overdraw) {
        (OverdrawMode::OpaqueQualified, OverdrawMode::OpaqueQualified) => {
            OverdrawMode::OpaqueQualified
        }
        _ => OverdrawMode::Disabled,
    };
    let Some(derived) = prepare_render_derivative(&mesh, effective_overdraw) else {
        return mesh;
    };
    *budget_remaining = budget_remaining.saturating_sub(byte_size);
    let width_label = match derived.index_width {
        IndexWidth::U16 => "u16",
        IndexWidth::U32 => "u32",
    };
    log::debug!(
        "hydrated in-memory render derivative for {blob_id}: index_width={width_label}, overdraw={:?}, triangles={}",
        derived.overdraw_mode,
        derived.triangle_count,
    );
    derived.mesh
}

struct ValidatedStaticAttributes<'a> {
    positions: &'a [[f32; 3]],
    normals: Option<&'a [[f32; 3]]>,
    uv_0: Option<&'a [[f32; 2]]>,
    uv_1: Option<&'a [[f32; 2]]>,
    tangents: Option<&'a [[f32; 4]]>,
    colors: Option<&'a [[f32; 4]]>,
}

/// Prepares a render-only vertex-cache, optional opaque overdraw, and
/// vertex-fetch optimized copy of `source`, returning `None` conservatively if
/// `source` is ineligible or fails exact attribute-multiset verification.
///
/// Canonical `source` is borrowed immutably and never mutated.
#[must_use]
fn prepare_render_derivative(
    source: &Mesh,
    overdraw_mode: OverdrawMode,
) -> Option<RenderDerivativeMesh> {
    if source.primitive_topology() != PrimitiveTopology::TriangleList {
        return None;
    }
    if source.has_morph_targets() {
        return None;
    }
    if !source.attributes().all(|(attr, _)| {
        ALLOWED_STATIC_ATTRIBUTES
            .iter()
            .any(|allowed| allowed.id == attr.id)
    }) {
        return None;
    }

    let attrs = extract_validated_attributes(source)?;
    let original_vertex_count = attrs.positions.len();
    let original_indices = extract_validated_indices(source, original_vertex_count)?;

    // Compact to referenced vertices first so indexed subsets with unused
    // vertices have a dense `0..used_count` domain before invoking
    // `meshopt::optimize_vertex_fetch_remap` (which resizes its output vector
    // to the number of visited vertices).
    let (used_old_vertices, compacted_indices) =
        compact_used_vertices(&original_indices, original_vertex_count)?;
    let used_vertex_count = used_old_vertices.len();

    let compacted_positions = gather_attribute(attrs.positions, &used_old_vertices);
    let compacted_normals = attrs
        .normals
        .map(|values| gather_attribute(values, &used_old_vertices));
    let compacted_uv_0 = attrs
        .uv_0
        .map(|values| gather_attribute(values, &used_old_vertices));
    let compacted_uv_1 = attrs
        .uv_1
        .map(|values| gather_attribute(values, &used_old_vertices));
    let compacted_tangents = attrs
        .tangents
        .map(|values| gather_attribute(values, &used_old_vertices));
    let compacted_colors = attrs
        .colors
        .map(|values| gather_attribute(values, &used_old_vertices));

    let mut optimized_indices =
        meshopt::optimize_vertex_cache(&compacted_indices, used_vertex_count);
    if optimized_indices.len() != compacted_indices.len() {
        return None;
    }

    if overdraw_mode == OverdrawMode::OpaqueQualified {
        let position_bytes = positions_to_le_bytes(&compacted_positions);
        let adapter = VertexDataAdapter::new(&position_bytes, 12, 0).ok()?;
        meshopt::optimize_overdraw_in_place(&mut optimized_indices, &adapter, OVERDRAW_THRESHOLD);
    }

    let source_triangles = compute_source_triangles(&compacted_indices, &optimized_indices)?;

    let remap = meshopt::optimize_vertex_fetch_remap(&optimized_indices, used_vertex_count);
    if remap.len() != used_vertex_count {
        return None;
    }
    let remapped_indices =
        meshopt::remap_index_buffer(Some(&optimized_indices), used_vertex_count, &remap);
    if remapped_indices.len() != optimized_indices.len()
        || remapped_indices
            .iter()
            .any(|&index| (index as usize) >= used_vertex_count)
    {
        return None;
    }

    let remapped_positions = remap_attribute(&compacted_positions, &remap, used_vertex_count)?;
    let remapped_normals = match &compacted_normals {
        Some(values) => Some(remap_attribute(values, &remap, used_vertex_count)?),
        None => None,
    };
    let remapped_uv_0 = match &compacted_uv_0 {
        Some(values) => Some(remap_attribute(values, &remap, used_vertex_count)?),
        None => None,
    };
    let remapped_uv_1 = match &compacted_uv_1 {
        Some(values) => Some(remap_attribute(values, &remap, used_vertex_count)?),
        None => None,
    };
    let remapped_tangents = match &compacted_tangents {
        Some(values) => Some(remap_attribute(values, &remap, used_vertex_count)?),
        None => None,
    };
    let remapped_colors = match &compacted_colors {
        Some(values) => Some(remap_attribute(values, &remap, used_vertex_count)?),
        None => None,
    };

    let output_attrs = ValidatedStaticAttributes {
        positions: &remapped_positions,
        normals: remapped_normals.as_deref(),
        uv_0: remapped_uv_0.as_deref(),
        uv_1: remapped_uv_1.as_deref(),
        tangents: remapped_tangents.as_deref(),
        colors: remapped_colors.as_deref(),
    };
    if !verify_exact_triangle_attribute_preservation(
        &attrs,
        &original_indices,
        &output_attrs,
        &remapped_indices,
        &source_triangles,
    ) {
        return None;
    }

    let mut derived_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
    );
    derived_mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, remapped_positions);
    if let Some(normals) = remapped_normals {
        derived_mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    }
    if let Some(uv_0) = remapped_uv_0 {
        derived_mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uv_0);
    }
    if let Some(uv_1) = remapped_uv_1 {
        derived_mesh.insert_attribute(Mesh::ATTRIBUTE_UV_1, uv_1);
    }
    if let Some(tangents) = remapped_tangents {
        derived_mesh.insert_attribute(Mesh::ATTRIBUTE_TANGENT, tangents);
    }
    if let Some(colors) = remapped_colors {
        derived_mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors);
    }

    // Keep maximum U16 index below `u16::MAX` (0xFFFF) to avoid primitive
    // restart sentinel collisions on backends that reserve 0xFFFF.
    let index_width = if used_vertex_count <= usize::from(u16::MAX) {
        let narrow: Vec<u16> = remapped_indices
            .iter()
            .map(|&index| u16::try_from(index).ok())
            .collect::<Option<Vec<_>>>()?;
        derived_mesh.insert_indices(Indices::U16(narrow));
        IndexWidth::U16
    } else {
        derived_mesh.insert_indices(Indices::U32(remapped_indices));
        IndexWidth::U32
    };

    Some(RenderDerivativeMesh {
        mesh: derived_mesh,
        index_width,
        overdraw_mode,
        triangle_count: source_triangles.len(),
    })
}

fn extract_validated_attributes(source: &Mesh) -> Option<ValidatedStaticAttributes<'_>> {
    let VertexAttributeValues::Float32x3(positions) = source.attribute(Mesh::ATTRIBUTE_POSITION)?
    else {
        return None;
    };
    let count = positions.len();
    if count == 0 || !all_finite_array(positions) {
        return None;
    }

    let normals = extract_optional_f32x3(source, Mesh::ATTRIBUTE_NORMAL, count)?;
    let uv_0 = extract_optional_f32x2(source, Mesh::ATTRIBUTE_UV_0, count)?;
    let uv_1 = extract_optional_f32x2(source, Mesh::ATTRIBUTE_UV_1, count)?;
    let tangents = extract_optional_f32x4(source, Mesh::ATTRIBUTE_TANGENT, count)?;
    let colors = extract_optional_f32x4(source, Mesh::ATTRIBUTE_COLOR, count)?;

    Some(ValidatedStaticAttributes {
        positions,
        normals,
        uv_0,
        uv_1,
        tangents,
        colors,
    })
}

fn extract_optional_f32x2(
    source: &Mesh,
    attribute: MeshVertexAttribute,
    expected_len: usize,
) -> Option<Option<&[[f32; 2]]>> {
    let Some(values) = source.attribute(attribute) else {
        return Some(None);
    };
    let VertexAttributeValues::Float32x2(slice) = values else {
        return None;
    };
    if slice.len() != expected_len || !all_finite_array(slice) {
        return None;
    }
    Some(Some(slice))
}

fn extract_optional_f32x3(
    source: &Mesh,
    attribute: MeshVertexAttribute,
    expected_len: usize,
) -> Option<Option<&[[f32; 3]]>> {
    let Some(values) = source.attribute(attribute) else {
        return Some(None);
    };
    let VertexAttributeValues::Float32x3(slice) = values else {
        return None;
    };
    if slice.len() != expected_len || !all_finite_array(slice) {
        return None;
    }
    Some(Some(slice))
}

fn extract_optional_f32x4(
    source: &Mesh,
    attribute: MeshVertexAttribute,
    expected_len: usize,
) -> Option<Option<&[[f32; 4]]>> {
    let Some(values) = source.attribute(attribute) else {
        return Some(None);
    };
    let VertexAttributeValues::Float32x4(slice) = values else {
        return None;
    };
    if slice.len() != expected_len || !all_finite_array(slice) {
        return None;
    }
    Some(Some(slice))
}

fn all_finite_array<const N: usize>(values: &[[f32; N]]) -> bool {
    values
        .iter()
        .flatten()
        .all(|component| component.is_finite())
}

fn extract_validated_indices(source: &Mesh, vertex_count: usize) -> Option<Vec<u32>> {
    let indices: Vec<u32> = match source.indices()? {
        Indices::U16(values) => values.iter().map(|&idx| u32::from(idx)).collect(),
        Indices::U32(values) => values.clone(),
    };
    if indices.is_empty() || !indices.len().is_multiple_of(3) {
        return None;
    }
    for tri in indices.chunks_exact(3) {
        let [a, b, c] = [tri[0], tri[1], tri[2]];
        if (a as usize) >= vertex_count
            || (b as usize) >= vertex_count
            || (c as usize) >= vertex_count
        {
            return None;
        }
        if a == b || b == c || c == a {
            return None;
        }
    }
    Some(indices)
}

fn compact_used_vertices(indices: &[u32], vertex_count: usize) -> Option<(Vec<u32>, Vec<u32>)> {
    let mut old_to_compact = vec![u32::MAX; vertex_count];
    let mut used_old = Vec::new();
    let mut compacted = Vec::with_capacity(indices.len());
    for &old_index in indices {
        let slot = old_to_compact.get_mut(old_index as usize)?;
        if *slot == u32::MAX {
            let next = u32::try_from(used_old.len()).ok()?;
            *slot = next;
            used_old.push(old_index);
        }
        compacted.push(*slot);
    }
    if used_old.is_empty() {
        return None;
    }
    Some((used_old, compacted))
}

fn gather_attribute<T: Copy>(values: &[T], used_old: &[u32]) -> Vec<T> {
    used_old
        .iter()
        .map(|&old_index| values[old_index as usize])
        .collect()
}

fn remap_attribute<T: Copy + Default>(
    values: &[T],
    remap: &[u32],
    vertex_count: usize,
) -> Option<Vec<T>> {
    if values.len() != vertex_count || remap.len() != vertex_count {
        return None;
    }
    let mut occupied = vec![false; vertex_count];
    let mut output = vec![T::default(); vertex_count];
    for (old_idx, &new_idx) in remap.iter().enumerate() {
        let target = new_idx as usize;
        if target >= vertex_count || occupied[target] {
            return None;
        }
        occupied[target] = true;
        output[target] = values[old_idx];
    }
    Some(output)
}

fn positions_to_le_bytes(positions: &[[f32; 3]]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(positions.len().saturating_mul(12));
    for position in positions {
        for component in position {
            bytes.extend_from_slice(&component.to_le_bytes());
        }
    }
    bytes
}

fn canonical_winding_triple(a: u32, b: u32, c: u32) -> [u32; 3] {
    if a <= b && a <= c {
        [a, b, c]
    } else if b <= a && b <= c {
        [b, c, a]
    } else {
        [c, a, b]
    }
}

fn compute_source_triangles(compacted_original: &[u32], reordered: &[u32]) -> Option<Vec<u32>> {
    if compacted_original.len() != reordered.len() {
        return None;
    }
    let tri_count = compacted_original.len() / 3;
    let mut buckets: BTreeMap<[u32; 3], VecDeque<u32>> = BTreeMap::new();
    for (tri_index, tri) in compacted_original.chunks_exact(3).enumerate() {
        let key = canonical_winding_triple(tri[0], tri[1], tri[2]);
        let index_u32 = u32::try_from(tri_index).ok()?;
        buckets.entry(key).or_default().push_back(index_u32);
    }

    let mut source_triangles = Vec::with_capacity(tri_count);
    for tri in reordered.chunks_exact(3) {
        let key = canonical_winding_triple(tri[0], tri[1], tri[2]);
        let source_index = buckets.get_mut(&key)?.pop_front()?;
        source_triangles.push(source_index);
    }
    if buckets.values().any(|queue| !queue.is_empty()) {
        return None;
    }
    Some(source_triangles)
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct VertexAttributeSignature {
    position: [u32; 3],
    normal: Option<[u32; 3]>,
    uv_0: Option<[u32; 2]>,
    uv_1: Option<[u32; 2]>,
    tangent: Option<[u32; 4]>,
    color: Option<[u32; 4]>,
}

fn optional_bits<const N: usize>(
    values: Option<&[[f32; N]]>,
    index: usize,
) -> Option<Option<[u32; N]>> {
    match values {
        None => Some(None),
        Some(slice) => Some(Some(slice.get(index)?.map(f32::to_bits))),
    }
}

fn vertex_signature(
    attrs: &ValidatedStaticAttributes<'_>,
    index: usize,
) -> Option<VertexAttributeSignature> {
    Some(VertexAttributeSignature {
        position: attrs.positions.get(index)?.map(f32::to_bits),
        normal: optional_bits(attrs.normals, index)?,
        uv_0: optional_bits(attrs.uv_0, index)?,
        uv_1: optional_bits(attrs.uv_1, index)?,
        tangent: optional_bits(attrs.tangents, index)?,
        color: optional_bits(attrs.colors, index)?,
    })
}

fn verify_exact_triangle_attribute_preservation(
    original: &ValidatedStaticAttributes<'_>,
    original_indices: &[u32],
    derived: &ValidatedStaticAttributes<'_>,
    derived_indices: &[u32],
    source_triangles: &[u32],
) -> bool {
    let tri_count = original_indices.len() / 3;
    if derived_indices.len() != original_indices.len() || source_triangles.len() != tri_count {
        return false;
    }
    let mut seen_source = vec![false; tri_count];
    for (out_tri, &src_tri) in source_triangles.iter().enumerate() {
        let src_idx = src_tri as usize;
        if src_idx >= tri_count || seen_source[src_idx] {
            return false;
        }
        seen_source[src_idx] = true;

        let orig_base = src_idx * 3;
        let out_base = out_tri * 3;
        let (Some(o0), Some(o1), Some(o2)) = (
            vertex_signature(original, original_indices[orig_base] as usize),
            vertex_signature(original, original_indices[orig_base + 1] as usize),
            vertex_signature(original, original_indices[orig_base + 2] as usize),
        ) else {
            return false;
        };
        let (Some(d0), Some(d1), Some(d2)) = (
            vertex_signature(derived, derived_indices[out_base] as usize),
            vertex_signature(derived, derived_indices[out_base + 1] as usize),
            vertex_signature(derived, derived_indices[out_base + 2] as usize),
        ) else {
            return false;
        };

        let same_cyclic_winding = (d0 == o0 && d1 == o1 && d2 == o2)
            || (d0 == o1 && d1 == o2 && d2 == o0)
            || (d0 == o2 && d1 == o0 && d2 == o1);
        if !same_cyclic_winding {
            return false;
        }
    }
    true
}

#[cfg(test)]
#[path = "../../tests/unit/cache/render_derivative_tests.rs"]
mod tests;
