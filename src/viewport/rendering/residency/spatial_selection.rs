//! Canonical occurrence coverage inside the existing residency-owned R-tree.
//!
//! Camera bounds are approximate admission hints; only this population's
//! explicitly qualified canonical bounds participate in rectangle exclusion.
//! No geometry or renderer entity is retained by the spatial index.
use std::collections::{BTreeMap, VecDeque};

use bevy::math::{DMat4, DVec3, DVec4};
use bevy::prelude::*;
use rstar::{AABB, RTreeObject, SelectionFunction};
use usd_bevy::live::source_mesh::{CanonicalSourceRevision, CanonicalStaticMeshInput};
use usd_bevy::{LiveStage, SchemaRegistry};
use usd_model::Bounds3;
use viewport_protocol::SceneAnchor;

use super::ResidencyAuthority;
use super::spatial::{CameraCandidateIndex, SpatialLeaf};
use crate::viewport::rendering::scene::SceneAnchorIndex;

// Incremental metadata preparation, not per-gesture resident enumeration.
const MEMBERS_PER_UPDATE: usize = 64;
const SOURCE_WORK_PER_UPDATE: usize = 1_000_000;

/// Conservative world-space AABB padding tier shared by broad-phase canonical
/// envelopes and narrow-phase world bounds validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorldBoundsMargin {
    /// Narrow-phase AABB padding applied when validating re-evaluated geometry.
    NarrowPhase,
    /// Broad-phase canonical envelope padding strictly enclosing `NarrowPhase`
    /// across all finite coordinates, including near-origin and large-offset
    /// transforms.
    CanonicalEnvelope,
}

impl WorldBoundsMargin {
    const fn epsilon_scale(self) -> f64 {
        match self {
            Self::NarrowPhase => 32.0 * f64::EPSILON,
            Self::CanonicalEnvelope => 64.0 * f64::EPSILON,
        }
    }
}

/// Transforms a finite local AABB into a conservatively padded world-space AABB.
///
/// Returns `None` if any input, transformed corner, or padded bound is
/// non-finite or if `min > max` on any axis.
pub(crate) fn conservative_world_bounds(
    (min, max): (DVec3, DVec3),
    matrix: DMat4,
    margin: WorldBoundsMargin,
) -> Option<(DVec3, DVec3)> {
    if !matrix.is_finite() || !min.is_finite() || !max.is_finite() || min.cmpgt(max).any() {
        return None;
    }
    let mut low = DVec3::splat(f64::INFINITY);
    let mut high = DVec3::splat(f64::NEG_INFINITY);
    for i in 0..8 {
        let corner = DVec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        );
        let world = matrix.transform_point3(corner);
        if !world.is_finite() {
            return None;
        }
        low = low.min(world);
        high = high.max(world);
    }
    // Include intermediate multiplication magnitudes and a unit floor so
    // near-origin axes and large cancelling affine sums retain a positive margin.
    let local = min.abs().max(max.abs());
    let magnitude = matrix.x_axis.truncate().abs() * local.x
        + matrix.y_axis.truncate().abs() * local.y
        + matrix.z_axis.truncate().abs() * local.z
        + matrix.w_axis.truncate().abs();
    let padding =
        (magnitude + DVec3::ONE) * margin.epsilon_scale() + DVec3::splat(f64::MIN_POSITIVE);
    let padded_low = low - padding;
    let padded_high = high + padding;
    (padded_low.is_finite() && padded_high.is_finite()).then_some((padded_low, padded_high))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CanonicalSpatialStamp {
    pub(crate) source: CanonicalSourceRevision,
    pub(crate) membership_revision: u64,
    pub(crate) scene_revision: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct CanonicalSpatialPart {
    pub(crate) source: SceneAnchor,
    pub(crate) bounds: Option<Bounds3>,
    pub(crate) purpose: String,
}

#[derive(Clone, Debug)]
pub(crate) struct CanonicalOccurrenceParts {
    pub(crate) anchor: SceneAnchor,
    pub(crate) parts: Vec<CanonicalSpatialPart>,
}

#[derive(Clone, Debug)]
pub(crate) struct CanonicalSpatialMember {
    pub(crate) bounds: Bounds3,
    pub(crate) occurrence: CanonicalOccurrenceParts,
}

#[derive(Clone, Debug)]
pub(crate) struct CanonicalUnresolvedMember {
    pub(crate) source: SceneAnchor,
    pub(crate) unknown_descendants: bool,
}

#[derive(Debug, Default)]
pub(super) struct CanonicalPopulation {
    source: Option<CanonicalSourceRevision>,
    membership_revision: u64,
    scene_revision: Option<u64>,
    ready: bool,
    pending: VecDeque<(SceneAnchor, Option<SceneAnchor>, bool)>,
    // Only during construction; transferred into R-tree leaves on completion.
    building: BTreeMap<SceneAnchor, CanonicalOccurrenceParts>,
    dynamic: Vec<CanonicalOccurrenceParts>,
    unresolved: Vec<CanonicalUnresolvedMember>,
}

impl CameraCandidateIndex {
    pub(super) fn retire_canonical_population(&mut self) {
        if self.canonical.source.is_some() || self.canonical.ready {
            let revision = self.canonical.membership_revision.wrapping_add(1);
            self.canonical = CanonicalPopulation {
                membership_revision: revision,
                ..Default::default()
            };
            self.replace_canonical_members(Vec::new());
        }
    }

    fn advance_canonical_population(&mut self, live: &LiveStage, index: &SceneAnchorIndex) {
        let Some(source) = CanonicalSourceRevision::capture(live)
            .filter(|_| index.canonical_spatial_membership_current(live))
        else {
            self.retire_canonical_population();
            return;
        };
        let scene_revision = index.revision();
        if self.canonical.source != Some(source)
            || self.canonical.scene_revision != Some(scene_revision)
        {
            self.retire_canonical_population();
            let Some(paths) = index.canonical_spatial_membership(live) else {
                return;
            };
            self.canonical.source = Some(source);
            self.canonical.scene_revision = Some(scene_revision);
            self.canonical.membership_revision = self.canonical.membership_revision.wrapping_add(1);
            self.canonical.pending = paths.into();
        }
        if self.canonical.ready {
            return;
        }
        let mut remaining = SOURCE_WORK_PER_UPDATE;
        for _ in 0..MEMBERS_PER_UPDATE {
            if remaining == 0 {
                break;
            }
            let Some((path, target, unknown)) = self.canonical.pending.pop_front() else {
                break;
            };
            if unknown {
                self.canonical.unresolved.push(CanonicalUnresolvedMember {
                    source: path.clone(),
                    unknown_descendants: true,
                });
            }
            match qualify_member(live, source, &path, remaining) {
                MemberQualification::NonGeometry => {}
                MemberQualification::Qualified(part, work) => {
                    remaining = remaining
                        .checked_sub(work)
                        .expect("source respects supplied budget");
                    if let Some(anchor) = target {
                        self.canonical
                            .building
                            .entry(anchor.clone())
                            .or_insert_with(|| CanonicalOccurrenceParts {
                                anchor,
                                parts: Vec::new(),
                            })
                            .parts
                            .push(part);
                    } else {
                        self.canonical.unresolved.push(CanonicalUnresolvedMember {
                            source: path,
                            unknown_descendants: false,
                        });
                    }
                }
                MemberQualification::Unresolved => {
                    // A source that cannot fit the remaining budget gets one
                    // fresh update allowance before being marked unresolved.
                    // Unknown-descendant evidence is inserted only once.
                    if remaining < SOURCE_WORK_PER_UPDATE {
                        self.canonical.pending.push_front((path, target, false));
                        break;
                    }
                    self.canonical.unresolved.push(CanonicalUnresolvedMember {
                        source: path,
                        unknown_descendants: false,
                    });
                    // Failed decoding/conversion may have consumed work.
                    // Do not continue a batch after unaccounted source cost.
                    break;
                }
            }
        }
        if self.canonical.pending.is_empty()
            && CanonicalSourceRevision::capture(live) == Some(source)
            && index.canonical_spatial_membership_current(live)
            && index.revision() == scene_revision
        {
            let (members, dynamic) =
                partition_occurrences(std::mem::take(&mut self.canonical.building).into_values());
            self.canonical.dynamic = dynamic;
            self.replace_canonical_members(members);
            self.canonical.ready = true;
            self.canonical.membership_revision = self.canonical.membership_revision.wrapping_add(1);
        }
    }
}

impl ResidencyAuthority {
    pub(crate) fn canonical_spatial_stamp(
        &self,
        live: &LiveStage,
        index: &SceneAnchorIndex,
    ) -> Option<CanonicalSpatialStamp> {
        let source = CanonicalSourceRevision::capture(live)?;
        let population = &self.spatial.canonical;
        (population.ready
            && population.source == Some(source)
            && population.scene_revision == Some(index.revision())
            && index.canonical_spatial_membership_current(live))
        .then_some(CanonicalSpatialStamp {
            source,
            membership_revision: population.membership_revision,
            scene_revision: index.revision(),
        })
    }

    /// Known unsupported geometry may require the resident route. Unknown
    /// descendants are not a fallback certificate; the canonical evaluator
    /// rejects them. This is a bounded ledger, never a renderer traversal.
    pub(crate) fn canonical_requires_resident_route(
        &self,
        index: &SceneAnchorIndex,
        max_unresolved: usize,
    ) -> bool {
        let unresolved = &self.spatial.canonical.unresolved;
        unresolved.len() <= max_unresolved
            && !unresolved.iter().any(|row| row.unknown_descendants)
            && unresolved
                .iter()
                .any(|row| index.visibility_override(&row.source) != Some(false))
    }

    /// Complete candidate set for the canonical population. Unbounded rows
    /// are returned separately and may never disappear due to tree pruning.
    /// For a window, each returned member retains *all* source parts, including
    /// those outside the query. No camera radius enters this query.
    /// An exhausted candidate limit returns no proof, never a partial set.
    pub(crate) fn canonical_rectangle_candidates(
        &self,
        stamp: CanonicalSpatialStamp,
        planes: [DVec4; 6],
        max_candidates: usize,
    ) -> Option<(Vec<&CanonicalOccurrenceParts>, &[CanonicalUnresolvedMember])> {
        let population = &self.spatial.canonical;
        if !population.ready
            || population.source != Some(stamp.source)
            || population.membership_revision != stamp.membership_revision
            || population.scene_revision != Some(stamp.scene_revision)
            || population.unresolved.len() > max_candidates
            || population.dynamic.len() > max_candidates
            || planes.iter().any(|plane| !plane.is_finite())
        {
            return None;
        }
        let members = population
            .dynamic
            .iter()
            .chain(
                self.spatial
                    .tree
                    .locate_with_selection_function(RectanglePlanes(planes))
                    .filter_map(|leaf| match leaf {
                        SpatialLeaf::Canonical(member) => Some(&member.occurrence),
                        SpatialLeaf::Camera(_) => None,
                    }),
            )
            .take(max_candidates.saturating_add(1))
            .collect::<Vec<_>>();
        if members.len() > max_candidates {
            return None;
        }
        Some((members, &population.unresolved))
    }
}

pub(super) fn sync_canonical_spatial_membership(
    live: Option<NonSend<LiveStage>>,
    index: Option<Res<SceneAnchorIndex>>,
    registry: Option<Res<SchemaRegistry>>,
    mut authority: ResMut<ResidencyAuthority>,
) {
    match (live.as_deref(), index.as_deref(), registry.as_deref()) {
        (Some(live), Some(index), Some(registry)) if registry.has_only_builtin_routes() => {
            authority.spatial.advance_canonical_population(live, index);
        }
        _ => authority.spatial.retire_canonical_population(),
    }
}

enum MemberQualification {
    NonGeometry,
    Qualified(CanonicalSpatialPart, usize),
    Unresolved,
}

fn qualify_member(
    live: &LiveStage,
    stamp: CanonicalSourceRevision,
    source: &SceneAnchor,
    budget: usize,
) -> MemberQualification {
    let unresolved = MemberQualification::Unresolved;
    let Ok(path) = openusd::sdf::path(&source.prim_path) else {
        return unresolved;
    };
    let Ok(prim) = live.stage.prim(path.clone()) else {
        return unresolved;
    };
    if !matches!(prim.authored_attributes_in_namespace("bevy"), Ok(attrs) if attrs.is_empty()) {
        return unresolved;
    }
    let Ok(kind) = prim.type_name() else {
        return unresolved;
    };
    // These built-in schemas do not attach render geometry themselves. Their
    // descendants still have their own population entries (including wrappers).
    if matches!(
        kind.as_deref(),
        None | Some(
            "" | "Xform"
                | "Scope"
                | "Material"
                | "Shader"
                | "NodeGraph"
                | "GeomSubset"
                | "Camera"
                | "SkelRoot"
                | "Skeleton"
                | "BlendShape"
                | "DistantLight"
                | "DomeLight"
                | "SphereLight"
                | "RectLight"
                | "DiskLight"
                | "CylinderLight"
        )
    ) {
        return MemberQualification::NonGeometry;
    }
    let Some(dynamic) =
        CanonicalStaticMeshInput::requires_evaluation(live, stamp, &source.prim_path)
    else {
        return unresolved;
    };
    let Ok(purpose) = usd_bevy::read::geom::read_effective_purpose(&live.stage, &path) else {
        return unresolved;
    };
    if dynamic {
        // No rest-pose AABB: all parts of this occurrence are candidates at
        // every gesture. Evaluation itself consumes the gesture work budget.
        return MemberQualification::Qualified(
            CanonicalSpatialPart {
                source: source.clone(),
                bounds: None,
                purpose,
            },
            1,
        );
    }
    let Some(input) = CanonicalStaticMeshInput::capture(live, stamp, &source.prim_path, budget)
    else {
        return unresolved;
    };
    let (min, max) = input.local_bounds();
    let Some((lo, hi)) = conservative_world_bounds(
        (min.as_dvec3(), max.as_dvec3()),
        input.world_from_local().as_dmat4(),
        WorldBoundsMargin::CanonicalEnvelope,
    ) else {
        return unresolved;
    };
    let bounds = Bounds3 {
        min: lo.to_array(),
        max: hi.to_array(),
    };
    MemberQualification::Qualified(
        CanonicalSpatialPart {
            source: source.clone(),
            bounds: Some(bounds),
            purpose,
        },
        input.source_work(),
    )
}

fn partition_occurrences(
    occurrences: impl IntoIterator<Item = CanonicalOccurrenceParts>,
) -> (Vec<CanonicalSpatialMember>, Vec<CanonicalOccurrenceParts>) {
    let mut spatial = Vec::new();
    let mut dynamic = Vec::new();
    for occurrence in occurrences {
        // A single unknown-time part makes the entire selectable occurrence
        // non-prunable. Window evaluation must still include static siblings.
        if occurrence.parts.iter().any(|part| part.bounds.is_none()) {
            dynamic.push(occurrence);
        } else if let Some(bounds) = occurrence
            .parts
            .iter()
            .filter_map(|part| part.bounds)
            .reduce(union_bounds)
        {
            spatial.push(CanonicalSpatialMember { bounds, occurrence });
        }
    }
    (spatial, dynamic)
}

fn union_bounds(left: Bounds3, right: Bounds3) -> Bounds3 {
    Bounds3 {
        min: DVec3::from_array(left.min)
            .min(DVec3::from_array(right.min))
            .to_array(),
        max: DVec3::from_array(left.max)
            .max(DVec3::from_array(right.max))
            .to_array(),
    }
}

struct RectanglePlanes([DVec4; 6]);
impl SelectionFunction<SpatialLeaf> for RectanglePlanes {
    fn should_unpack_parent(&self, envelope: &AABB<[f64; 3]>) -> bool {
        let min = DVec3::from_array(envelope.lower());
        let max = DVec3::from_array(envelope.upper());
        // An invalid parent envelope is never evidence of a miss.
        if !min.is_finite() || !max.is_finite() || min.cmpgt(max).any() {
            return true;
        }
        self.0.iter().all(|plane| {
            let n = plane.truncate();
            let corner = DVec3::new(
                if n.x < 0.0 { min.x } else { max.x },
                if n.y < 0.0 { min.y } else { max.y },
                if n.z < 0.0 { min.z } else { max.z },
            );
            let distance = n.dot(corner) + plane.w;
            let magnitude = n.abs().dot(corner.abs()) + plane.w.abs() + 1.0;
            !distance.is_finite()
                || !magnitude.is_finite()
                || distance >= -64.0 * f64::EPSILON * magnitude
        })
    }

    fn should_unpack_leaf(&self, leaf: &SpatialLeaf) -> bool {
        matches!(leaf, SpatialLeaf::Canonical(_)) && self.should_unpack_parent(&leaf.envelope())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/residency/canonical_spatial_selection_tests.rs"]
mod tests;
