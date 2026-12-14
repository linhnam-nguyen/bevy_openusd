use std::f64::consts::TAU;

use super::math::{Pos2, Rect};
use ecolor::Color32;
use epaint::{Mesh, PathStroke, TessellationOptions, Tessellator, TextureId};
pub(crate) use epaint::{Shape, Stroke};
use glam::{DMat4, DVec3};

use super::shape_depth::{DepthMesh, ProjectedPoint};

const STEPS_PER_RAD: f64 = 20.0;

pub(crate) struct ShapeBuilder {
    mvp: DMat4,
    viewport: Rect,
    pixels_per_point: f32,
}

impl ShapeBuilder {
    pub(crate) fn new(mvp: DMat4, viewport: Rect, pixels_per_point: f32) -> Self {
        Self {
            mvp,
            viewport,
            pixels_per_point,
        }
    }

    fn tessellate_shape(
        &self,
        shape: Shape,
        points: &[ProjectedPoint],
        filled: bool,
        closed: bool,
    ) -> DepthMesh {
        let mut tessellator = Tessellator::new(
            self.pixels_per_point,
            TessellationOptions {
                feathering: true,
                ..Default::default()
            },
            Default::default(),
            Default::default(),
        );
        let mut mesh = Mesh::default();
        tessellator.tessellate_shape(shape, &mut mesh);
        mesh.texture_id = TextureId::default();
        DepthMesh::new(mesh, points, filled, closed)
    }

    fn project(&self, point: DVec3) -> Option<ProjectedPoint> {
        let clip = self.mvp * point.extend(1.0);
        if !clip.is_finite() || clip.w <= 0.0 {
            return None;
        }
        let ndc = clip / clip.w;
        if !(0.0..=1.0).contains(&ndc.z) {
            return None;
        }
        let center = self.viewport.center();
        let pos = Pos2::new(
            (f64::from(center.x) + ndc.x * f64::from(self.viewport.width()) * 0.5) as f32,
            (f64::from(center.y) - ndc.y * f64::from(self.viewport.height()) * 0.5) as f32,
        );
        (pos.x.is_finite() && pos.y.is_finite()).then_some(ProjectedPoint {
            pos,
            depth: ndc.z as f32,
        })
    }

    fn project_all(&self, points: &[DVec3]) -> Option<Vec<ProjectedPoint>> {
        points.iter().map(|point| self.project(*point)).collect()
    }

    fn arc_points(
        &self,
        radius: f64,
        start_angle: f64,
        end_angle: f64,
    ) -> Option<Vec<ProjectedPoint>> {
        let angle = f64::clamp(end_angle - start_angle, -TAU, TAU);
        let step_count = steps(angle).max(2);
        let step_size = angle / (step_count - 1) as f64;
        (0..step_count)
            .map(|i| {
                let a = start_angle + step_size * i as f64;
                self.project(DVec3::new(a.cos() * radius, 0.0, a.sin() * radius))
            })
            .collect()
    }

    pub(crate) fn arc(
        &self,
        radius: f64,
        start_angle: f64,
        end_angle: f64,
        stroke: impl Into<Stroke>,
    ) -> DepthMesh {
        let Some(mut points) = self.arc_points(radius, start_angle, end_angle) else {
            return DepthMesh::invalid_projection();
        };
        let closed = points
            .first()
            .zip(points.last())
            .is_some_and(|(first, last)| first.pos.distance(last.pos) < 1e-2);
        if closed {
            points.pop();
        }
        let positions = points.iter().map(|point| point.pos).collect();
        let shape = if closed {
            Shape::closed_line(positions, stroke.into())
        } else {
            Shape::line(positions, stroke.into())
        };
        self.tessellate_shape(shape, &points, false, closed)
    }

    pub(crate) fn circle(&self, radius: f64, stroke: impl Into<Stroke>) -> DepthMesh {
        self.arc(radius, 0.0, TAU, stroke)
    }

    pub(crate) fn filled_circle(
        &self,
        radius: f64,
        color: Color32,
        stroke: impl Into<PathStroke>,
    ) -> DepthMesh {
        let Some(mut points) = self.arc_points(radius, 0.0, TAU) else {
            return DepthMesh::invalid_projection();
        };
        points.pop();
        self.filled_polygon(&points, color, stroke)
    }

    fn filled_polygon(
        &self,
        points: &[ProjectedPoint],
        color: impl Into<Color32>,
        stroke: impl Into<PathStroke>,
    ) -> DepthMesh {
        if points.len() < 3 {
            return DepthMesh::default();
        }
        self.tessellate_shape(
            Shape::convex_polygon(
                points.iter().map(|point| point.pos).collect(),
                color,
                stroke,
            ),
            points,
            true,
            true,
        )
    }

    pub(crate) fn line_segment(
        &self,
        from: DVec3,
        to: DVec3,
        stroke: impl Into<Stroke>,
    ) -> DepthMesh {
        let Some((from, to)) = self.project(from).zip(self.project(to)) else {
            return DepthMesh::invalid_projection();
        };
        self.tessellate_shape(
            Shape::LineSegment {
                points: [from.pos, to.pos],
                stroke: stroke.into(),
            },
            &[from, to],
            false,
            false,
        )
    }

    pub(crate) fn arrow(&self, from: DVec3, to: DVec3, stroke: impl Into<Stroke>) -> DepthMesh {
        let stroke = stroke.into();
        let Some((start, end)) = self.project(from).zip(self.project(to)) else {
            return DepthMesh::invalid_projection();
        };
        let cross = (end.pos - start.pos).normalized().rot90() * stroke.width / 2.0;
        let points = [
            ProjectedPoint {
                pos: start.pos - cross,
                ..start
            },
            ProjectedPoint {
                pos: start.pos + cross,
                ..start
            },
            end,
        ];
        self.filled_polygon(&points, stroke.color, Stroke::NONE)
    }

    pub(crate) fn polygon(
        &self,
        points: &[DVec3],
        fill: impl Into<Color32>,
        stroke: impl Into<PathStroke>,
    ) -> DepthMesh {
        let Some(points) = self.project_all(points) else {
            return DepthMesh::invalid_projection();
        };
        self.filled_polygon(&points, fill, stroke)
    }

    pub(crate) fn polyline(&self, points: &[DVec3], stroke: impl Into<PathStroke>) -> DepthMesh {
        let Some(points) = self.project_all(points) else {
            return DepthMesh::invalid_projection();
        };
        if points.len() < 2 {
            return DepthMesh::default();
        }
        self.tessellate_shape(
            Shape::line(points.iter().map(|point| point.pos).collect(), stroke),
            &points,
            false,
            false,
        )
    }

    pub(crate) fn sector(
        &self,
        radius: f64,
        start_angle: f64,
        end_angle: f64,
        fill: impl Into<Color32>,
        stroke: impl Into<PathStroke>,
    ) -> DepthMesh {
        let angle_delta = end_angle - start_angle;
        let step_count = steps(angle_delta.abs());

        if step_count < 2 {
            return DepthMesh::default();
        }

        let mut points = Vec::with_capacity(step_count + 1);

        let step_size = angle_delta / (step_count - 1) as f64;

        if ((start_angle - end_angle).abs() - TAU).abs() < step_size.abs() {
            return self.filled_circle(radius, fill.into(), stroke);
        }

        points.push(DVec3::new(0.0, 0.0, 0.0));

        let (sin_step, cos_step) = step_size.sin_cos();
        let (mut sin_angle, mut cos_angle) = start_angle.sin_cos();

        for _ in 0..step_count {
            let x = cos_angle * radius;
            let z = sin_angle * radius;

            points.push(DVec3::new(x, 0.0, z));

            let new_sin = sin_angle * cos_step + cos_angle * sin_step;
            let new_cos = cos_angle * cos_step - sin_angle * sin_step;

            sin_angle = new_sin;
            cos_angle = new_cos;
        }

        self.polygon(&points, fill, stroke)
    }
}

fn steps(angle: f64) -> usize {
    (STEPS_PER_RAD * angle.abs()).ceil().max(1.0) as usize
}
