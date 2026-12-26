//! Exact 3D Euclidean primitives, Voronoi distance queries, and uniform spatial hash grid.

use std::collections::HashMap;

const MAX_CELLS_PER_ITEM: u64 = 64;
const MAX_QUERY_CELLS: u64 = 4_096;
const MIN_CELL_SIZE_METERS: f64 = 1e-6;
const CELL_BOUNDARY_EPSILON_FACTOR: f64 = 1e-9;
const CELL_BOUNDARY_MIN_EPSILON: f64 = 1e-12;
const ZERO_TOL_DISTANCE_SQ_GUARD: f64 = 1e-26;

/// Two-dimensional point or vector in a triangle's local orthonormal plane frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Vec2 {
    pub(super) x: f64,
    pub(super) y: f64,
}

impl Vec2 {
    #[must_use]
    pub(super) const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub(super) fn sub(self, other: Self) -> Self {
        Self {
            x: self.x - other.x,
            y: self.y - other.y,
        }
    }

    #[must_use]
    pub(super) fn cross(self, other: Self) -> f64 {
        self.x * other.y - self.y * other.x
    }

    #[must_use]
    pub(super) fn length_sq(self) -> f64 {
        self.x * self.x + self.y * self.y
    }
}

/// Three-dimensional point or vector in canonical meters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Vec3 {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) z: f64,
}

impl Vec3 {
    #[must_use]
    pub(super) const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    #[must_use]
    pub(super) fn add(self, other: Self) -> Self {
        Self {
            x: self.x + other.x,
            y: self.y + other.y,
            z: self.z + other.z,
        }
    }

    #[must_use]
    pub(super) fn sub(self, other: Self) -> Self {
        Self {
            x: self.x - other.x,
            y: self.y - other.y,
            z: self.z - other.z,
        }
    }

    #[must_use]
    pub(super) fn scale(self, factor: f64) -> Self {
        Self {
            x: self.x * factor,
            y: self.y * factor,
            z: self.z * factor,
        }
    }

    #[must_use]
    pub(super) fn dot(self, other: Self) -> f64 {
        self.x * other.x + self.y * other.y + self.z * other.z
    }

    #[must_use]
    pub(super) fn cross(self, other: Self) -> Self {
        Self {
            x: self.y * other.z - self.z * other.y,
            y: self.z * other.x - self.x * other.z,
            z: self.x * other.y - self.y * other.x,
        }
    }

    #[must_use]
    pub(super) fn length_sq(self) -> f64 {
        self.dot(self)
    }

    #[must_use]
    pub(super) fn length(self) -> f64 {
        self.length_sq().sqrt()
    }

    #[must_use]
    pub(super) fn distance_sq(self, other: Self) -> f64 {
        self.sub(other).length_sq()
    }

    #[must_use]
    pub(super) fn distance(self, other: Self) -> f64 {
        self.distance_sq(other).sqrt()
    }

    #[must_use]
    pub(super) fn normalized(self) -> Option<Self> {
        let len = self.length();
        if !len.is_finite() || len <= 0.0 {
            return None;
        }
        Some(self.scale(1.0 / len))
    }

    #[must_use]
    fn min(self, other: Self) -> Self {
        Self {
            x: self.x.min(other.x),
            y: self.y.min(other.y),
            z: self.z.min(other.z),
        }
    }

    #[must_use]
    fn max(self, other: Self) -> Self {
        Self {
            x: self.x.max(other.x),
            y: self.y.max(other.y),
            z: self.z.max(other.z),
        }
    }
}

/// Axis-aligned bounding box in canonical meters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Aabb3 {
    pub(super) min: Vec3,
    pub(super) max: Vec3,
}

impl Aabb3 {
    #[must_use]
    pub(super) const fn from_min_max(min: Vec3, max: Vec3) -> Self {
        Self { min, max }
    }

    #[must_use]
    pub(super) const fn from_point(point: Vec3) -> Self {
        Self {
            min: point,
            max: point,
        }
    }

    pub(super) fn expand_point(&mut self, point: Vec3) {
        self.min = self.min.min(point);
        self.max = self.max.max(point);
    }

    pub(super) fn expand_aabb(&mut self, other: Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    #[must_use]
    pub(super) fn inflated(self, margin: f64) -> Self {
        let delta = Vec3::new(margin, margin, margin);
        Self {
            min: self.min.sub(delta),
            max: self.max.add(delta),
        }
    }

    #[must_use]
    pub(super) fn max_axis_delta(&self, other: &Self) -> f64 {
        let dx_min = (self.min.x - other.min.x).abs();
        let dy_min = (self.min.y - other.min.y).abs();
        let dz_min = (self.min.z - other.min.z).abs();
        let dx_max = (self.max.x - other.max.x).abs();
        let dy_max = (self.max.y - other.max.y).abs();
        let dz_max = (self.max.z - other.max.z).abs();
        dx_min
            .max(dy_min)
            .max(dz_min)
            .max(dx_max)
            .max(dy_max)
            .max(dz_max)
    }

    #[must_use]
    fn max_extent(self) -> f64 {
        let size = self.max.sub(self.min);
        size.x.max(size.y).max(size.z)
    }

    #[must_use]
    fn diagonal_length(self) -> f64 {
        self.max.sub(self.min).length()
    }
}

/// Non-degenerate oriented triangle in canonical meters.
#[derive(Clone, Copy, Debug)]
pub(super) struct Triangle3 {
    pub(super) a: Vec3,
    pub(super) b: Vec3,
    pub(super) c: Vec3,
    pub(super) normal: Vec3,
    pub(super) aabb: Aabb3,
}

impl Triangle3 {
    /// Builds a validated triangle, returning `None` when its area is non-finite
    /// or does not exceed `min_area`.
    #[must_use]
    pub(super) fn try_new(a: Vec3, b: Vec3, c: Vec3, min_area: f64) -> Option<Self> {
        let cross = b.sub(a).cross(c.sub(a));
        let cross_len = cross.length();
        let area = 0.5 * cross_len;
        if !area.is_finite() || area <= min_area {
            return None;
        }
        let normal = cross.scale(1.0 / cross_len);
        let mut aabb = Aabb3::from_point(a);
        aabb.expand_point(b);
        aabb.expand_point(c);
        Some(Self {
            a,
            b,
            c,
            normal,
            aabb,
        })
    }

    #[must_use]
    pub(super) fn centroid(self) -> Vec3 {
        self.a.add(self.b).add(self.c).scale(1.0 / 3.0)
    }

    #[must_use]
    pub(super) fn max_vertex_to_centroid_radius(self) -> f64 {
        let center = self.centroid();
        let da = self.a.distance(center);
        let db = self.b.distance(center);
        let dc = self.c.distance(center);
        da.max(db).max(dc)
    }
}

/// Non-degenerate 3D line segment in canonical meters.
#[derive(Clone, Copy, Debug)]
pub(super) struct Segment3 {
    pub(super) a: Vec3,
    pub(super) b: Vec3,
    pub(super) aabb: Aabb3,
}

impl Segment3 {
    /// Builds a validated segment, returning `None` when its length is non-finite
    /// or does not exceed `min_length`.
    #[must_use]
    pub(super) fn try_new(a: Vec3, b: Vec3, min_length: f64) -> Option<Self> {
        let len = a.distance(b);
        if !len.is_finite() || len <= min_length {
            return None;
        }
        let mut aabb = Aabb3::from_point(a);
        aabb.expand_point(b);
        Some(Self { a, b, aabb })
    }

    #[must_use]
    pub(super) fn midpoint(self) -> Vec3 {
        self.a.add(self.b).scale(0.5)
    }

    #[must_use]
    pub(super) fn length(self) -> f64 {
        self.a.distance(self.b)
    }
}

/// Builds a deterministic right-handed orthonormal basis `(u, v)` spanning the
/// plane orthogonal to unit `normal`.
#[must_use]
pub(super) fn orthonormal_basis(normal: Vec3) -> (Vec3, Vec3) {
    let reference = if normal.x.abs() < 0.9 {
        Vec3::new(1.0, 0.0, 0.0)
    } else {
        Vec3::new(0.0, 1.0, 0.0)
    };
    let u = normal
        .cross(reference)
        .normalized()
        .unwrap_or(Vec3::new(1.0, 0.0, 0.0));
    let v = normal.cross(u);
    (u, v)
}

/// Computes the exact squared Euclidean distance from `point` to triangle `(a, b, c)`
/// using Christer Ericson's Voronoi region projection.
#[must_use]
pub(super) fn point_to_triangle_distance_sq(point: Vec3, a: Vec3, b: Vec3, c: Vec3) -> f64 {
    let ab = b.sub(a);
    let ac = c.sub(a);
    let ap = point.sub(a);
    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return point.distance_sq(a);
    }

    let bp = point.sub(b);
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return point.distance_sq(b);
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let denom = d1 - d3;
        let v = if denom > 0.0 { d1 / denom } else { 0.0 };
        let closest = a.add(ab.scale(v));
        return point.distance_sq(closest);
    }

    let cp = point.sub(c);
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return point.distance_sq(c);
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let denom = d2 - d6;
        let w = if denom > 0.0 { d2 / denom } else { 0.0 };
        let closest = a.add(ac.scale(w));
        return point.distance_sq(closest);
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let denom = (d4 - d3) + (d5 - d6);
        let w = if denom > 0.0 { (d4 - d3) / denom } else { 0.0 };
        let closest = b.add(c.sub(b).scale(w));
        return point.distance_sq(closest);
    }

    let denom_sum = va + vb + vc;
    if denom_sum <= 0.0 {
        return point
            .distance_sq(a)
            .min(point.distance_sq(b))
            .min(point.distance_sq(c));
    }
    let inv_denom = 1.0 / denom_sum;
    let v = vb * inv_denom;
    let w = vc * inv_denom;
    let closest = a.add(ab.scale(v)).add(ac.scale(w));
    point.distance_sq(closest)
}

/// Maps a coordinate into an overflow-safe 3D welding grid cell index clamped to
/// `[i64::MIN + 1, i64::MAX - 1]` so `[-1, 0, +1]` neighbor lookups never overflow.
#[must_use]
pub(super) fn weld_cell_coord(coord: f64, weld_eps: f64) -> i64 {
    let scaled = (coord / weld_eps).floor();
    if !scaled.is_finite() || scaled <= ((i64::MIN + 1) as f64) {
        i64::MIN + 1
    } else if scaled >= ((i64::MAX - 1) as f64) {
        i64::MAX - 1
    } else {
        scaled as i64
    }
}

/// Computes the exact squared Euclidean distance from `point` to segment `(a, b)`.
#[must_use]
pub(super) fn point_to_segment_distance_sq(point: Vec3, a: Vec3, b: Vec3) -> f64 {
    let ab = b.sub(a);
    let ap = point.sub(a);
    let len_sq = ab.length_sq();
    if len_sq <= 0.0 {
        return point.distance_sq(a);
    }
    let t = (ap.dot(ab) / len_sq).clamp(0.0, 1.0);
    let closest = a.add(ab.scale(t));
    point.distance_sq(closest)
}

/// Uniform 3D spatial hash grid indexing item AABBs inflated by a tolerance margin.
pub(super) struct SpatialHashGrid {
    cell_size: f64,
    item_count: usize,
    cells: HashMap<(i64, i64, i64), Vec<usize>>,
    overflow: Vec<usize>,
}

impl SpatialHashGrid {
    /// Builds a spatial hash grid over `aabbs`, inflating each entry by `inflation`.
    #[must_use]
    pub(super) fn build(aabbs: &[Aabb3], inflation: f64) -> Self {
        let Some(&first) = aabbs.first() else {
            return Self {
                cell_size: MIN_CELL_SIZE_METERS,
                item_count: 0,
                cells: HashMap::new(),
                overflow: Vec::new(),
            };
        };

        let mut overall = first;
        let mut extent_sum = 0.0;
        for &aabb in aabbs {
            overall.expand_aabb(aabb);
            extent_sum += aabb.max_extent();
        }

        let count_f = aabbs.len() as f64;
        let avg_extent = extent_sum / count_f;
        let scene_cell = overall.diagonal_length() / count_f.cbrt().max(1.0);
        let cell_size = avg_extent
            .max(scene_cell * 0.5)
            .max(inflation * 4.0)
            .max(MIN_CELL_SIZE_METERS);
        let boundary_pad =
            (cell_size * CELL_BOUNDARY_EPSILON_FACTOR).max(CELL_BOUNDARY_MIN_EPSILON);
        let total_inflation = inflation + boundary_pad;

        let mut cells: HashMap<(i64, i64, i64), Vec<usize>> = HashMap::new();
        let mut overflow = Vec::new();

        for (index, &aabb) in aabbs.iter().enumerate() {
            let expanded = aabb.inflated(total_inflation);
            let Some(((x0, x1), (y0, y1), (z0, z1), count)) =
                cell_range_for_aabb(expanded, cell_size)
            else {
                overflow.push(index);
                continue;
            };
            if count > MAX_CELLS_PER_ITEM {
                overflow.push(index);
                continue;
            }
            for ix in x0..=x1 {
                for iy in y0..=y1 {
                    for iz in z0..=z1 {
                        cells.entry((ix, iy, iz)).or_default().push(index);
                    }
                }
            }
        }

        Self {
            cell_size,
            item_count: aabbs.len(),
            cells,
            overflow,
        }
    }

    /// Collects deduplicated candidate item indices whose stored AABB overlaps `point`.
    pub(super) fn query_point(&self, point: Vec3, out: &mut Vec<usize>) {
        out.clear();
        if self.item_count == 0 {
            return;
        }
        out.extend_from_slice(&self.overflow);
        if let Some(cell) = cell_coords_for_point(point, self.cell_size)
            && let Some(bucket) = self.cells.get(&cell)
        {
            out.extend_from_slice(bucket);
        }
        out.sort_unstable();
        out.dedup();
    }

    /// Collects deduplicated candidate item indices whose stored AABB overlaps `aabb`.
    pub(super) fn query_aabb(&self, aabb: Aabb3, out: &mut Vec<usize>) {
        out.clear();
        if self.item_count == 0 {
            return;
        }
        let Some(((x0, x1), (y0, y1), (z0, z1), count)) = cell_range_for_aabb(aabb, self.cell_size)
        else {
            out.extend(0..self.item_count);
            return;
        };
        if count > MAX_QUERY_CELLS {
            out.extend(0..self.item_count);
            return;
        }

        out.extend_from_slice(&self.overflow);
        for ix in x0..=x1 {
            for iy in y0..=y1 {
                for iz in z0..=z1 {
                    if let Some(bucket) = self.cells.get(&(ix, iy, iz)) {
                        out.extend_from_slice(bucket);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
    }
}

fn cell_coords_for_point(point: Vec3, cell_size: f64) -> Option<(i64, i64, i64)> {
    let ix = coord_to_cell(point.x, cell_size)?;
    let iy = coord_to_cell(point.y, cell_size)?;
    let iz = coord_to_cell(point.z, cell_size)?;
    Some((ix, iy, iz))
}

fn cell_range_for_aabb(
    aabb: Aabb3,
    cell_size: f64,
) -> Option<((i64, i64), (i64, i64), (i64, i64), u64)> {
    let x0 = coord_to_cell(aabb.min.x, cell_size)?;
    let x1 = coord_to_cell(aabb.max.x, cell_size)?;
    let y0 = coord_to_cell(aabb.min.y, cell_size)?;
    let y1 = coord_to_cell(aabb.max.y, cell_size)?;
    let z0 = coord_to_cell(aabb.min.z, cell_size)?;
    let z1 = coord_to_cell(aabb.max.z, cell_size)?;

    let nx = x1.abs_diff(x0).saturating_add(1);
    let ny = y1.abs_diff(y0).saturating_add(1);
    let nz = z1.abs_diff(z0).saturating_add(1);
    let count = nx.saturating_mul(ny).saturating_mul(nz);
    Some(((x0, x1), (y0, y1), (z0, z1), count))
}

fn coord_to_cell(coord: f64, cell_size: f64) -> Option<i64> {
    let scaled = (coord / cell_size).floor();
    if !scaled.is_finite() || scaled < (i64::MIN as f64) || scaled > (i64::MAX as f64) {
        return None;
    }
    Some(scaled as i64)
}

/// Grid-accelerated 3D vertex welder merging points within Euclidean `weld_eps`.
pub(super) struct VertexWelder {
    weld_eps: f64,
    eps_sq: f64,
    reps: Vec<Vec3>,
    grid: HashMap<(i64, i64, i64), Vec<usize>>,
}

impl VertexWelder {
    #[must_use]
    pub(super) fn new(weld_eps: f64) -> Self {
        Self {
            weld_eps,
            eps_sq: weld_eps * weld_eps,
            reps: Vec::new(),
            grid: HashMap::new(),
        }
    }

    pub(super) fn weld(&mut self, point: Vec3) -> usize {
        let cx = weld_cell_coord(point.x, self.weld_eps);
        let cy = weld_cell_coord(point.y, self.weld_eps);
        let cz = weld_cell_coord(point.z, self.weld_eps);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    if let Some(bucket) = self.grid.get(&(cx + dx, cy + dy, cz + dz)) {
                        for &id in bucket {
                            if self.reps[id].distance_sq(point) <= self.eps_sq {
                                return id;
                            }
                        }
                    }
                }
            }
        }
        let id = self.reps.len();
        self.reps.push(point);
        self.grid.entry((cx, cy, cz)).or_default().push(id);
        id
    }

    #[must_use]
    pub(super) fn reps(&self) -> &[Vec3] {
        &self.reps
    }

    #[must_use]
    pub(super) fn into_reps(self) -> Vec<Vec3> {
        self.reps
    }
}

/// Returns a cyclic rotation of `items` starting at `start`.
#[must_use]
pub(super) fn rotate_slice<T: Clone>(items: &[T], start: usize) -> Vec<T> {
    let mut out = Vec::with_capacity(items.len());
    out.extend_from_slice(&items[start..]);
    out.extend_from_slice(&items[..start]);
    out
}

/// Returns the squared Euclidean tolerance threshold with a tiny guard for zero tolerance.
#[must_use]
pub(super) fn effective_tol_sq(tolerance_meters: f64) -> f64 {
    if tolerance_meters == 0.0 {
        ZERO_TOL_DISTANCE_SQ_GUARD
    } else {
        tolerance_meters * tolerance_meters
    }
}
