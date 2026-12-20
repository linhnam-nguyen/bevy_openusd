//! Geometric select-through coverage in the authoritative viewport.
//!
//! The caller supplies qualified world geometry and the existing clipping
//! evaluator's occurrence planes. This module neither discovers occurrences
//! nor authorizes a selection transaction.

use bevy::math::{DMat4, DVec2, DVec3, DVec4};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Direction {
    Window,
    Crossing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GeometryError {
    InvalidRectangle,
    InvalidView,
    InvalidPlane,
    InvalidGeometry,
    NumericalFailure,
    BudgetExceeded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SurfaceRelation {
    Empty,
    Contained,
    Intersecting,
    Outside,
}

/// One smallest geometric occurrence can consist of multiple material subsets
/// or meshes. Window selection must consider every retained source surface,
/// including parts outside the rectangle. An empty occurrence never qualifies.
#[derive(Default, Debug)]
pub(super) struct OccurrenceCoverage {
    has_surface: bool,
    has_outside_surface: bool,
    has_intersection: bool,
}

impl OccurrenceCoverage {
    pub(super) fn include(&mut self, relation: SurfaceRelation) {
        match relation {
            SurfaceRelation::Empty => {}
            SurfaceRelation::Contained => {
                self.has_surface = true;
                self.has_intersection = true;
            }
            SurfaceRelation::Intersecting => {
                self.has_surface = true;
                self.has_outside_surface = true;
                self.has_intersection = true;
            }
            SurfaceRelation::Outside => {
                self.has_surface = true;
                self.has_outside_surface = true;
            }
        }
    }

    // Only the negative window result and positive crossing result are final.
    pub(super) fn decided(&self, direction: Direction) -> bool {
        match direction {
            Direction::Window => self.has_outside_surface,
            Direction::Crossing => self.has_intersection,
        }
    }

    pub(super) fn qualifies(&self, direction: Direction) -> bool {
        match direction {
            Direction::Window => self.has_surface && !self.has_outside_surface,
            Direction::Crossing => self.has_intersection,
        }
    }
}

/// The rectangle is expressed relative to the rendered content, not the
/// outer WebView or stream's physical pixel dimensions. A captured release
/// may lie outside the content; only the endpoint is clamped. Direction is
/// determined before normalization.
#[derive(Clone, Copy, Debug)]
pub(super) struct SelectionRectangle {
    pub(super) direction: Direction,
    min_ndc: DVec2,
    max_ndc: DVec2,
}

impl SelectionRectangle {
    pub(super) fn from_content_pixels(
        start: DVec2,
        end: DVec2,
        extent: DVec2,
    ) -> Result<Self, GeometryError> {
        if !start.is_finite()
            || !end.is_finite()
            || !extent.is_finite()
            || extent.cmple(DVec2::ZERO).any()
            || start.cmplt(DVec2::ZERO).any()
            || start.cmpgt(extent).any()
        {
            return Err(GeometryError::InvalidRectangle);
        }
        let direction = if end.x >= start.x {
            Direction::Window
        } else {
            Direction::Crossing
        };
        let end = end.clamp(DVec2::ZERO, extent);
        let to_ndc = |point: DVec2| {
            let unit = point / extent;
            DVec2::new(2.0 * unit.x - 1.0, 1.0 - 2.0 * unit.y)
        };
        let start = to_ndc(start);
        let end = to_ndc(end);
        let min_ndc = start.min(end);
        let max_ndc = start.max(end);
        if min_ndc.cmpge(max_ndc).any() {
            return Err(GeometryError::InvalidRectangle);
        }
        Ok(Self {
            direction,
            min_ndc,
            max_ndc,
        })
    }

    fn clip_planes(self) -> [DVec4; 4] {
        // WebGPU homogeneous clip coordinates: x,y in [-w,w], z in [0,w].
        // Test in homogeneous space rather than dividing before near clipping.
        [
            DVec4::new(1.0, 0.0, 0.0, -self.min_ndc.x),
            DVec4::new(-1.0, 0.0, 0.0, self.max_ndc.x),
            DVec4::new(0.0, 1.0, 0.0, -self.min_ndc.y),
            DVec4::new(0.0, -1.0, 0.0, self.max_ndc.y),
        ]
    }
}

/// Pulls the camera depth and rectangle half spaces back into world space.
/// Both orthographic and reverse-Z perspective cameras use z in [0,w].
/// Lateral viewport edges are deliberately not used to shrink the retained
/// surface for window containment: an offscreen part is not inside the window.
/// This is geometric select-through, not fragment visibility or cap picking.
#[derive(Debug)]
pub(super) struct GeometryQuery {
    direction: Direction,
    clip_from_world: DMat4,
    depth: [DVec4; 2],
    rectangle: [DVec4; 4],
    // Reuse scratch storage across the whole query. A convex triangle clipped
    // by twelve box planes, two depth planes and four rectangle planes has at
    // most 21 vertices; no per-triangle heap allocation on the admitted route.
    polygon: Vec<DVec3>,
    scratch: Vec<DVec3>,
    remaining_primitives: usize,
}

impl GeometryQuery {
    pub(super) fn new(
        rectangle: SelectionRectangle,
        clip_from_world: DMat4,
        primitive_budget: usize,
    ) -> Result<Self, GeometryError> {
        let determinant = clip_from_world.determinant();
        if !clip_from_world.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return Err(GeometryError::InvalidView);
        }
        let transpose = clip_from_world.transpose();
        let depth = [DVec4::Z, DVec4::W - DVec4::Z].map(|plane| transpose * plane);
        let direction = rectangle.direction;
        let rectangle = rectangle.clip_planes().map(|plane| transpose * plane);
        if depth
            .iter()
            .chain(&rectangle)
            .any(|plane| !plane.is_finite())
        {
            return Err(GeometryError::InvalidView);
        }
        Ok(Self {
            direction,
            clip_from_world,
            depth,
            rectangle,
            polygon: Vec::with_capacity(24),
            scratch: Vec::with_capacity(24),
            remaining_primitives: primitive_budget,
        })
    }

    pub(super) fn direction(&self) -> Direction {
        self.direction
    }

    /// The exact same world-space half-spaces drive R-tree broad phase and
    /// geometric evaluation, including reverse-Z near/far clipping.
    pub(super) fn spatial_planes(&self) -> [DVec4; 6] {
        [
            self.depth[0],
            self.depth[1],
            self.rectangle[0],
            self.rectangle[1],
            self.rectangle[2],
            self.rectangle[3],
        ]
    }

    /// Conservative broad-phase rejection only. Bounds must cover the entire
    /// occurrence, including all source parts; missing or stale bounds must
    /// not be passed as a proof. A possible overlap always requires geometry.
    pub(super) fn may_intersect_bounds(
        &self,
        min: DVec3,
        max: DVec3,
        occurrence_planes: &[DVec4],
    ) -> Result<bool, GeometryError> {
        validate_occurrence_planes(occurrence_planes)?;
        if !min.is_finite() || !max.is_finite() || min.cmpgt(max).any() {
            return Err(GeometryError::InvalidGeometry);
        }
        for plane in occurrence_planes
            .iter()
            .chain(&self.depth)
            .chain(&self.rectangle)
        {
            // Maximize the affine half-space over the full AABB. The outward
            // numerical allowance prevents a borderline value being used as
            // a conservative rejection proof.
            let corner = DVec3::new(
                if plane.x >= 0.0 { max.x } else { min.x },
                if plane.y >= 0.0 { max.y } else { min.y },
                if plane.z >= 0.0 { max.z } else { min.z },
            );
            let distance = signed_distance(*plane, corner)?;
            let magnitude = plane.truncate().abs().dot(corner.abs()) + plane.w.abs() + 1.0;
            if !magnitude.is_finite() {
                return Err(GeometryError::NumericalFailure);
            }
            if distance < -64.0 * f64::EPSILON * magnitude {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn triangle(
        &mut self,
        vertices: [DVec3; 3],
        occurrence_planes: &[DVec4],
    ) -> Result<SurfaceRelation, GeometryError> {
        self.consume_budget()?;
        if vertices.iter().any(|vertex| !vertex.is_finite()) {
            return Err(GeometryError::InvalidGeometry);
        }
        validate_occurrence_planes(occurrence_planes)?;
        // Zero-area triangles have no source surface. Nonfinite computations
        // are errors rather than silently dropping a possibly valid triangle.
        if !has_area(&vertices)? {
            return Ok(SurfaceRelation::Empty);
        }
        self.polygon.clear();
        self.polygon.extend(vertices);
        for plane in occurrence_planes.iter().chain(&self.depth) {
            clip_polygon(&mut self.polygon, &mut self.scratch, *plane)?;
            if self.polygon.len() < 3 {
                return Ok(SurfaceRelation::Empty);
            }
        }
        if !has_area(&self.polygon)? {
            return Ok(SurfaceRelation::Empty);
        }
        self.validate_projectable()?;
        if wholly_inside(&self.polygon, &self.rectangle)? {
            return Ok(SurfaceRelation::Contained);
        }
        for plane in self.rectangle {
            clip_polygon(&mut self.polygon, &mut self.scratch, plane)?;
            if self.polygon.is_empty() {
                return Ok(SurfaceRelation::Outside);
            }
        }
        // Closed rectangle edges count for geometric crossing, even if the
        // overlap is a boundary segment. Raster sample coverage is separate.
        Ok(SurfaceRelation::Intersecting)
    }

    /// Exact straight centerline segment coverage for a provider that has
    /// qualified those semantics. Rendered ribbons/tubes use their triangles;
    /// this is not a substitute for their width or a curve tessellation proof.
    pub(super) fn segment(
        &mut self,
        mut vertices: [DVec3; 2],
        occurrence_planes: &[DVec4],
    ) -> Result<SurfaceRelation, GeometryError> {
        self.consume_budget()?;
        validate_occurrence_planes(occurrence_planes)?;
        if vertices.iter().any(|vertex| !vertex.is_finite()) {
            return Err(GeometryError::InvalidGeometry);
        }
        for plane in occurrence_planes.iter().chain(&self.depth) {
            if !clip_segment(&mut vertices, *plane)? {
                return Ok(SurfaceRelation::Empty);
            }
        }
        if vertices[0] == vertices[1] {
            return Ok(SurfaceRelation::Empty);
        }
        for vertex in vertices {
            validate_projectable(self.clip_from_world, vertex)?;
        }
        if wholly_inside(&vertices, &self.rectangle)? {
            return Ok(SurfaceRelation::Contained);
        }
        for plane in self.rectangle {
            if !clip_segment(&mut vertices, plane)? {
                return Ok(SurfaceRelation::Outside);
            }
        }
        Ok(SurfaceRelation::Intersecting)
    }

    fn validate_projectable(&self) -> Result<(), GeometryError> {
        for &vertex in &self.polygon {
            validate_projectable(self.clip_from_world, vertex)?;
        }
        Ok(())
    }

    fn consume_budget(&mut self) -> Result<(), GeometryError> {
        self.remaining_primitives = self
            .remaining_primitives
            .checked_sub(1)
            .ok_or(GeometryError::BudgetExceeded)?;
        Ok(())
    }
}

fn validate_occurrence_planes(planes: &[DVec4]) -> Result<(), GeometryError> {
    // The existing crop and section box each supply six affine half spaces.
    if planes.len() > 12
        || planes
            .iter()
            .any(|plane| !plane.is_finite() || plane.truncate() == DVec3::ZERO)
    {
        return Err(GeometryError::InvalidPlane);
    }
    Ok(())
}

fn signed_distance(plane: DVec4, point: DVec3) -> Result<f64, GeometryError> {
    let distance = plane.truncate().dot(point) + plane.w;
    if !distance.is_finite() {
        return Err(GeometryError::NumericalFailure);
    }
    Ok(distance)
}

fn validate_projectable(matrix: DMat4, point: DVec3) -> Result<(), GeometryError> {
    let clip = matrix * point.extend(1.0);
    if !clip.is_finite() || clip.w <= 0.0 {
        return Err(GeometryError::NumericalFailure);
    }
    Ok(())
}

fn wholly_inside(points: &[DVec3], planes: &[DVec4]) -> Result<bool, GeometryError> {
    for &plane in planes {
        for &point in points {
            if signed_distance(plane, point)? < 0.0 {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn has_area(points: &[DVec3]) -> Result<bool, GeometryError> {
    let Some(&origin) = points.first() else {
        return Ok(false);
    };
    for pair in points[1..].windows(2) {
        let cross = (pair[0] - origin).cross(pair[1] - origin);
        if !cross.is_finite() {
            return Err(GeometryError::NumericalFailure);
        }
        if cross != DVec3::ZERO {
            return Ok(true);
        }
    }
    Ok(false)
}

fn intersection(a: DVec3, b: DVec3, da: f64, db: f64) -> Result<DVec3, GeometryError> {
    let denominator = da - db;
    if !denominator.is_finite() || denominator == 0.0 {
        return Err(GeometryError::NumericalFailure);
    }
    let t = da / denominator;
    if !t.is_finite() || !(0.0..=1.0).contains(&t) {
        return Err(GeometryError::NumericalFailure);
    }
    let point = a.lerp(b, t);
    if !point.is_finite() {
        return Err(GeometryError::NumericalFailure);
    }
    Ok(point)
}

fn push_distinct(points: &mut Vec<DVec3>, point: DVec3) {
    if points.last() != Some(&point) {
        points.push(point);
    }
}

fn clip_polygon(
    points: &mut Vec<DVec3>,
    scratch: &mut Vec<DVec3>,
    plane: DVec4,
) -> Result<(), GeometryError> {
    scratch.clear();
    let Some(&last) = points.last() else {
        return Ok(());
    };
    let mut previous = last;
    let mut previous_distance = signed_distance(plane, previous)?;
    for &point in points.iter() {
        let distance = signed_distance(plane, point)?;
        if (previous_distance >= 0.0) != (distance >= 0.0) {
            let crossing = intersection(previous, point, previous_distance, distance)?;
            push_distinct(scratch, crossing);
        }
        if distance >= 0.0 {
            push_distinct(scratch, point);
        }
        previous = point;
        previous_distance = distance;
    }
    if scratch.len() > 1 && scratch.first() == scratch.last() {
        scratch.pop();
    }
    std::mem::swap(points, scratch);
    Ok(())
}

fn clip_segment(points: &mut [DVec3; 2], plane: DVec4) -> Result<bool, GeometryError> {
    let a = signed_distance(plane, points[0])?;
    let b = signed_distance(plane, points[1])?;
    match (a >= 0.0, b >= 0.0) {
        (false, false) => Ok(false),
        (true, true) => Ok(true),
        (inside, _) => {
            let crossing = intersection(points[0], points[1], a, b)?;
            points[if inside { 1 } else { 0 }] = crossing;
            Ok(true)
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/rectangle_geometry_tests.rs"]
mod tests;
