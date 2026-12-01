//! Qualify the coplanar rounding exception without admitting a nearer occluder.

use bevy::math::Affine3;
use bevy::prelude::Mesh;
use bevy::render::sync_world::MainEntity;
use bevy::render::view::ExtractedView;

use super::GroupMask;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum DepthMode {
    Exact,
    Coplanar,
}

#[derive(Clone, Copy)]
pub(super) struct LocalBounds {
    min: [f32; 3],
    max: [f32; 3],
}

impl LocalBounds {
    pub(super) fn from_mesh(mesh: &Mesh, budget: &mut usize) -> Option<Self> {
        let (min, max) = if let Ok(attribute) = mesh.try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        {
            let vertices = attribute?.as_float3()?;
            *budget = budget.checked_sub(vertices.len())?;
            let mut min = *vertices.first()?;
            let mut max = min;
            for vertex in vertices {
                for axis in 0..3 {
                    if !vertex[axis].is_finite() {
                        return None;
                    }
                    min[axis] = min[axis].min(vertex[axis]);
                    max[axis] = max[axis].max(vertex[axis]);
                }
            }
            (min, max)
        } else {
            // Bevy retains the position extents after moving mesh data to the GPU.
            let bounds = mesh.final_aabb.as_ref()?;
            (bounds.min.to_array(), bounds.max.to_array())
        };
        (0..3)
            .all(|axis| min[axis].is_finite() && max[axis].is_finite() && min[axis] <= max[axis])
            .then_some(Self { min, max })
    }

    pub(super) fn world(self, transform: Affine3) -> Option<WorldBounds> {
        let columns = [
            transform.matrix3.x_axis.to_array(),
            transform.matrix3.y_axis.to_array(),
            transform.matrix3.z_axis.to_array(),
        ];
        let translation = transform.translation.to_array();
        let mut min = [0.0; 3];
        let mut max = [0.0; 3];
        let mut plane = None;
        for axis in 0..3 {
            let mut lo = f64::from(translation[axis]);
            let mut hi = lo;
            let mut magnitude = lo.abs();
            let mut exact_constant = true;
            for local_axis in 0..3 {
                let coefficient = f64::from(columns[local_axis][axis]);
                let a = coefficient * f64::from(self.min[local_axis]);
                let b = coefficient * f64::from(self.max[local_axis]);
                lo += a.min(b);
                hi += a.max(b);
                magnitude += a.abs().max(b.abs());
                exact_constant &= coefficient == 0.0
                    || (self.min[local_axis] == 0.0 && self.max[local_axis] == 0.0);
            }
            if !lo.is_finite() || !hi.is_finite() || !magnitude.is_finite() {
                return None;
            }
            if exact_constant {
                // Every varying local coordinate has zero coefficient. No epsilon
                // or near-plane rounding is used to establish plane identity.
                min[axis] = lo;
                max[axis] = hi;
                plane = Some(Plane {
                    axis,
                    coordinate: lo,
                });
            } else {
                // Outward padding only makes a proof harder; it never merges planes.
                let padding =
                    32.0 * f64::from(f32::EPSILON) * magnitude + f64::from(f32::MIN_POSITIVE);
                min[axis] = lo - padding;
                max[axis] = hi + padding;
            }
        }
        Some(WorldBounds { min, max, plane })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Plane {
    axis: usize,
    coordinate: f64,
}

#[derive(Clone, Copy)]
pub(super) struct WorldBounds {
    min: [f64; 3],
    max: [f64; 3],
    plane: Option<Plane>,
}

impl WorldBounds {
    fn overlaps(self, other: Self) -> bool {
        (0..3).all(|axis| self.min[axis] <= other.max[axis] && other.min[axis] <= self.max[axis])
    }
}

pub(super) struct DepthContributor {
    pub(super) entity: MainEntity,
    pub(super) groups: GroupMask,
    pub(super) bounds: Option<WorldBounds>,
}

fn camera_side(view: &ExtractedView, plane: Plane) -> Option<bool> {
    if view.clip_from_world.is_some() {
        return None;
    }
    let projection = view.clip_from_view;
    let side = if projection.z_axis.w == -1.0 && projection.w_axis.w == 0.0 {
        f64::from(view.world_from_view.translation().to_array()[plane.axis]) - plane.coordinate
    } else if projection.z_axis.w == 0.0 && projection.w_axis.w == 1.0 {
        f64::from(view.world_from_view.affine().matrix3.z_axis.to_array()[plane.axis])
    } else {
        return None;
    };
    (side.is_finite() && side != 0.0).then_some(side > 0.0)
}

/// The exception is only safe if every possible scene depth contributor is on
/// the identical plane or strictly behind it. Distinct near surfaces therefore
/// cannot gain visibility through the positive bias. Unprovable overlapping
/// group memberships use the existing complete-group color fallback.
pub(super) fn qualify(
    view: &ExtractedView,
    contributors: &[DepthContributor],
    entity: MainEntity,
    groups: GroupMask,
    allow_coplanar: bool,
) -> (DepthMode, GroupMask) {
    // One ordinary contributor has no independently tessellated mesh to qualify.
    if let [own] = contributors {
        return (
            DepthMode::Exact,
            if own.entity == entity && own.bounds.is_some() {
                0
            } else {
                groups
            },
        );
    }
    let Some(own) = contributors.iter().find(|item| item.entity == entity) else {
        return (DepthMode::Exact, groups);
    };
    let Some(bounds) = own.bounds else {
        return (DepthMode::Exact, groups);
    };
    let mut ambiguous = 0;
    for other in contributors {
        if other.entity != entity && other.bounds.is_none_or(|other| bounds.overlaps(other)) {
            ambiguous |= groups & !other.groups;
        }
    }
    if ambiguous == 0 {
        return (DepthMode::Exact, 0);
    }
    let safe = allow_coplanar
        && bounds.plane.is_some_and(|plane| {
            camera_side(view, plane).is_some_and(|positive| {
                contributors.iter().all(|other| {
                    other.bounds.is_some_and(|other| {
                        other.plane == Some(plane)
                            || if positive {
                                other.max[plane.axis] < plane.coordinate
                            } else {
                                other.min[plane.axis] > plane.coordinate
                            }
                    })
                })
            })
        });
    if safe {
        (DepthMode::Coplanar, 0)
    } else {
        (DepthMode::Exact, ambiguous)
    }
}
