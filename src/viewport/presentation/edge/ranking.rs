//! Active camera qualification, view visibility filtering, and screen-space
//! priority ranking for budgeted edge overlays.

use bevy::camera::primitives::{Aabb, Frustum, MeshAabb};
use bevy::camera::visibility::{InheritedVisibility, ViewVisibility, VisibleEntities};
use bevy::ecs::hierarchy::ChildOf;
use bevy::prelude::*;
use usd_bevy::route::volume::{VolumeRelation, classify_box, conservative_plane};

use super::EdgeOverlay;

const CAMERA_POS_QUANTUM: f32 = 0.05;
const CAMERA_DIR_QUANTUM: f32 = 64.0;
const CAMERA_PROJ_QUANTUM: f32 = 50.0;
const VIEWPORT_PX_QUANTUM: u32 = 16;
const DEFAULT_VIEWPORT_HEIGHT_PX: f32 = 1080.0;
const RANK_QUANTUM: f32 = 16.0;
const RANK_QUANTIZE_LIMIT: f32 = 16_384.0;
const MIN_SURFACE_DISTANCE: f32 = 1.0e-3;
const MAX_ANCESTOR_HOPS: usize = 64;

/// World-space axis-aligned bounding box derived from an entity's local bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WorldAabb {
    pub(super) min: Vec3,
    pub(super) max: Vec3,
}

impl WorldAabb {
    /// Transforms a local-space `(center, half_extents)` box through
    /// `world_from_local` into a conservative world-space AABB.
    #[must_use]
    pub(super) fn from_local(
        world_from_local: Mat4,
        local_center: Vec3,
        local_half: Vec3,
    ) -> Option<Self> {
        if !world_from_local.is_finite()
            || !local_center.is_finite()
            || !local_half.is_finite()
            || local_half.min_element() < 0.0
        {
            return None;
        }
        let world_center = world_from_local.transform_point3(local_center);
        let x = world_from_local.x_axis.truncate().abs();
        let y = world_from_local.y_axis.truncate().abs();
        let z = world_from_local.z_axis.truncate().abs();
        let world_half = x * local_half.x + y * local_half.y + z * local_half.z;
        let min = world_center - world_half;
        let max = world_center + world_half;
        (min.is_finite() && max.is_finite()).then_some(Self { min, max })
    }

    pub(super) fn union(&mut self, other: Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    #[must_use]
    pub(super) fn center(self) -> Vec3 {
        (self.min + self.max) * 0.5
    }

    #[must_use]
    pub(super) fn radius(self) -> f32 {
        ((self.max - self.min) * 0.5).length()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuantizedCameraView {
    entity_bits: u64,
    position: [i64; 3],
    forward: [i16; 3],
    up: [i16; 3],
    is_orthographic: bool,
    proj_x_scale: i64,
    proj_y_scale: i64,
    viewport_px: [u32; 2],
    has_visible_entities: bool,
}

/// Quantized snapshot of all active 3D cameras used to trigger budget
/// re-ranking on meaningful camera motion without churning on micro-jitter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct QuantizedCameraSignature {
    views: Vec<QuantizedCameraView>,
}

/// Resolved world-space pose, projection scale, and frustum for one active 3D camera.
#[derive(Debug, Clone, Copy)]
pub(super) struct ActiveCameraSnapshot {
    position: Vec3,
    is_orthographic: bool,
    proj_y_scale: f32,
    viewport_height: f32,
    frustum_planes: [Vec4; 6],
}

/// Collection of active 3D camera snapshots and their quantized signature.
#[derive(Debug, Clone, Default)]
pub(super) struct ActiveCameraSet {
    pub(super) views: Vec<ActiveCameraSnapshot>,
    pub(super) signature: QuantizedCameraSignature,
    pub(super) any_has_visible_entities: bool,
}

impl ActiveCameraSet {
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
}

/// Visibility and ranking result for one USD source entity under budget.
#[derive(Debug, Clone, Copy)]
pub(super) struct EntityViewQualification {
    pub(super) visible: bool,
    pub(super) priority_rank: u32,
    pub(super) distance_rank: u32,
    pub(super) world_aabb: Option<WorldAabb>,
}

/// Inputs required to evaluate an entity's view visibility and visual priority.
pub(super) struct EntityVisibilityInputs<'a> {
    pub(super) entity: Entity,
    pub(super) mesh_id: AssetId<Mesh>,
    pub(super) local_aabb: Option<&'a Aabb>,
    pub(super) global_transform: Option<Ref<'a, GlobalTransform>>,
    pub(super) local_transform: Option<Ref<'a, Transform>>,
    pub(super) visibility: Option<&'a Visibility>,
    pub(super) inherited_visibility: Option<Ref<'a, InheritedVisibility>>,
    pub(super) view_visibility: Option<Ref<'a, ViewVisibility>>,
    pub(super) has_no_cpu_culling: bool,
    pub(super) entity_added: bool,
    pub(super) transform_changed: bool,
    pub(super) camera_changed: bool,
    pub(super) any_source_view_visible: bool,
}

/// Collects all active [`Camera3d`] views into deterministic snapshots and a
/// quantized change-detection signature.
pub(super) fn collect_active_cameras(
    cameras: &Query<
        (
            Entity,
            &Camera,
            Ref<GlobalTransform>,
            Option<Ref<Transform>>,
            &Projection,
            Option<&Frustum>,
            Option<&VisibleEntities>,
        ),
        With<Camera3d>,
    >,
) -> ActiveCameraSet {
    let mut active: Vec<_> = cameras
        .iter()
        .filter(|(_, camera, _, _, _, _, _)| camera.is_active)
        .collect();
    active.sort_unstable_by_key(|(entity, _, _, _, _, _, _)| entity.to_bits());

    let mut set = ActiveCameraSet::default();
    for (entity, camera, global, local, projection, frustum, visible_entities) in active {
        let effective_global = effective_camera_global(global, local);
        let clip_from_view = projection.get_clip_from_view();
        let resolved_frustum = if clip_from_view.is_finite() {
            projection.compute_frustum(&effective_global)
        } else if let Some(existing) = frustum {
            *existing
        } else {
            continue;
        };
        let frustum_planes = resolved_frustum
            .half_spaces
            .map(|half_space| conservative_plane(half_space.normal_d()));

        let is_orthographic = matches!(projection, Projection::Orthographic(_));
        let proj_x_scale = {
            let x = clip_from_view.x_axis.x.abs();
            if x.is_finite() && x > f32::EPSILON {
                x
            } else {
                1.0
            }
        };
        let proj_y_scale = {
            let y = clip_from_view.y_axis.y.abs();
            if y.is_finite() && y > f32::EPSILON {
                y
            } else {
                1.0
            }
        };
        let viewport_px = camera.physical_viewport_size().unwrap_or(UVec2::ZERO);
        let viewport_height = if viewport_px.y > 0 {
            viewport_px.y as f32
        } else {
            DEFAULT_VIEWPORT_HEIGHT_PX
        };
        let has_visible_entities = visible_entities
            .is_some_and(|visible| visible.entities.values().any(|list| !list.is_empty()));
        set.any_has_visible_entities |= has_visible_entities;

        let position = effective_global.translation();
        let forward = effective_global.forward().as_vec3();
        let up = effective_global.up().as_vec3();

        set.views.push(ActiveCameraSnapshot {
            position,
            is_orthographic,
            proj_y_scale,
            viewport_height,
            frustum_planes,
        });
        set.signature.views.push(QuantizedCameraView {
            entity_bits: entity.to_bits(),
            position: quantize_vec3(position, CAMERA_POS_QUANTUM),
            forward: quantize_dir(forward),
            up: quantize_dir(up),
            is_orthographic,
            proj_x_scale: quantize_scalar_i64(proj_x_scale, CAMERA_PROJ_QUANTUM),
            proj_y_scale: quantize_scalar_i64(proj_y_scale, CAMERA_PROJ_QUANTUM),
            viewport_px: [
                viewport_px.x / VIEWPORT_PX_QUANTUM,
                viewport_px.y / VIEWPORT_PX_QUANTUM,
            ],
            has_visible_entities,
        });
    }
    set
}

/// Evaluates whether an entity is visible to any active view and computes its
/// screen-space diameter priority rank and camera distance rank.
pub(super) fn qualify_entity_for_budget(
    inputs: EntityVisibilityInputs<'_>,
    cameras: &ActiveCameraSet,
    mesh_assets: &Assets<Mesh>,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> EntityViewQualification {
    if is_entity_hidden(&inputs, parents) {
        return EntityViewQualification {
            visible: false,
            priority_rank: u32::MAX,
            distance_rank: u32::MAX,
            world_aabb: None,
        };
    }

    let world_from_local = effective_entity_world_matrix(
        inputs.entity,
        inputs.global_transform.as_ref(),
        inputs.local_transform.as_ref(),
        parents,
    );
    let local_bounds = resolve_local_bounds(inputs.local_aabb, inputs.mesh_id, mesh_assets);
    let world_aabb = local_bounds
        .and_then(|(center, half)| WorldAabb::from_local(world_from_local, center, half));

    if cameras.is_empty() {
        // Headless fallback: honor explicit `ViewVisibility(false)` without
        // dropping entities that received default `ViewVisibility::HIDDEN` via
        // `#[require]` when no visibility check pass ever ran.
        if let Some(view_vis) = inputs.view_visibility.as_ref()
            && !view_vis.get()
        {
            let explicit_without_visibility = inputs.visibility.is_none();
            let populated_in_world = !inputs.has_no_cpu_culling
                && (inputs.any_source_view_visible
                    || (!view_vis.is_added() && view_vis.is_changed()));
            if explicit_without_visibility || populated_in_world {
                return EntityViewQualification {
                    visible: false,
                    priority_rank: u32::MAX,
                    distance_rank: u32::MAX,
                    world_aabb,
                };
            }
        }
        return EntityViewQualification {
            visible: true,
            priority_rank: 0,
            distance_rank: 0,
            world_aabb,
        };
    }

    let authoritative_view_visibility = !inputs.camera_changed
        && !inputs.transform_changed
        && !inputs.entity_added
        && !inputs.has_no_cpu_culling
        && cameras.any_has_visible_entities;
    if authoritative_view_visibility
        && inputs
            .view_visibility
            .as_ref()
            .is_some_and(|view_vis| !view_vis.get())
    {
        return EntityViewQualification {
            visible: false,
            priority_rank: u32::MAX,
            distance_rank: u32::MAX,
            world_aabb,
        };
    }

    let mut visible_in_any_camera = false;
    let mut best_diameter = 0.0f32;
    let mut nearest_distance = f32::INFINITY;

    for camera in &cameras.views {
        if let Some((local_center, local_half)) = local_bounds
            && classify_box(
                &camera.frustum_planes,
                world_from_local,
                local_center,
                local_half,
            ) == VolumeRelation::Outside
        {
            continue;
        }
        visible_in_any_camera = true;

        let (center, radius) = match world_aabb {
            Some(aabb) => (aabb.center(), aabb.radius()),
            None => (world_from_local.w_axis.truncate(), 0.0),
        };
        let center_distance = (center - camera.position).length();
        if center_distance.is_finite() {
            nearest_distance = nearest_distance.min(center_distance);
        }
        let projected_diameter = if camera.is_orthographic {
            2.0 * radius * camera.proj_y_scale * camera.viewport_height
        } else {
            let surface_distance = (center_distance - radius).max(MIN_SURFACE_DISTANCE);
            2.0 * radius * camera.proj_y_scale * camera.viewport_height / surface_distance
        };
        if projected_diameter.is_finite() {
            best_diameter = best_diameter.max(projected_diameter);
        }
    }

    if !visible_in_any_camera {
        return EntityViewQualification {
            visible: false,
            priority_rank: u32::MAX,
            distance_rank: u32::MAX,
            world_aabb,
        };
    }

    EntityViewQualification {
        visible: true,
        priority_rank: descending_size_rank(best_diameter),
        distance_rank: ascending_distance_rank(nearest_distance),
        world_aabb,
    }
}

/// Returns `true` when `candidate` equals `target` or lies strictly beneath
/// `target` in the USD prim path hierarchy.
#[must_use]
pub(super) fn is_prim_path_match(candidate: &str, target: &str) -> bool {
    if candidate == target {
        return true;
    }
    if target == "/" {
        return candidate.starts_with('/');
    }
    candidate
        .strip_prefix(target)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns `true` when `entity` equals `ancestor` or descends from `ancestor`
/// through [`ChildOf`] links.
#[must_use]
pub(super) fn is_descendant_of(
    mut entity: Entity,
    ancestor: Entity,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> bool {
    for _ in 0..=MAX_ANCESTOR_HOPS {
        if entity == ancestor {
            return true;
        }
        let Ok((Some(parent), _)) = parents.get(entity) else {
            return false;
        };
        entity = parent.0;
    }
    false
}

/// Converts a projected screen-space diameter into a monotonic descending
/// priority rank (larger diameter -> smaller rank -> higher priority).
#[must_use]
pub(super) fn descending_size_rank(projected_diameter: f32) -> u32 {
    if !projected_diameter.is_finite() || projected_diameter <= 0.0 {
        return u32::MAX;
    }
    let quantized = if projected_diameter < RANK_QUANTIZE_LIMIT {
        (projected_diameter * RANK_QUANTUM).round() / RANK_QUANTUM
    } else {
        projected_diameter
    };
    u32::MAX - quantized.max(0.0).to_bits()
}

/// Converts a non-negative camera distance into a monotonic ascending rank
/// (nearer camera distance -> smaller rank -> higher priority).
#[must_use]
pub(super) fn ascending_distance_rank(distance: f32) -> u32 {
    if !distance.is_finite() || distance < 0.0 {
        return u32::MAX;
    }
    let quantized = if distance < RANK_QUANTIZE_LIMIT {
        (distance * RANK_QUANTUM).round() / RANK_QUANTUM
    } else {
        distance
    };
    quantized.max(0.0).to_bits()
}

fn is_entity_hidden(
    inputs: &EntityVisibilityInputs<'_>,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> bool {
    if matches!(inputs.visibility, Some(Visibility::Hidden)) {
        return true;
    }
    if has_hidden_ancestor(inputs.entity, parents) {
        return true;
    }
    if let Some(inherited) = inputs.inherited_visibility.as_ref()
        && !inherited.get()
    {
        // When `Visibility` is absent, `InheritedVisibility::HIDDEN` was
        // inserted explicitly. When `Visibility` is present, its `#[require]`
        // initializes `InheritedVisibility` to `HIDDEN` on frame 0 before
        // `VisibilityPropagate` runs, so only trust `false` once `!is_added()`.
        if inputs.visibility.is_none() || !inherited.is_added() {
            return true;
        }
    }
    false
}

fn has_hidden_ancestor(
    mut entity: Entity,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> bool {
    for _ in 0..MAX_ANCESTOR_HOPS {
        let Ok((Some(parent), _)) = parents.get(entity) else {
            return false;
        };
        entity = parent.0;
        if let Ok((_, Some(Visibility::Hidden))) = parents.get(entity) {
            return true;
        }
    }
    false
}

fn effective_camera_global(
    global: Ref<'_, GlobalTransform>,
    local: Option<Ref<'_, Transform>>,
) -> GlobalTransform {
    if let Some(local) = local
        && ((*global == GlobalTransform::IDENTITY && *local != Transform::IDENTITY)
            || (local.is_changed() && !global.is_changed()))
    {
        return GlobalTransform::from(*local);
    }
    *global
}

fn effective_entity_world_matrix(
    entity: Entity,
    global: Option<&Ref<'_, GlobalTransform>>,
    local: Option<&Ref<'_, Transform>>,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> Mat4 {
    if let Some(global) = global {
        let is_root = parents
            .get(entity)
            .ok()
            .and_then(|(parent, _)| parent)
            .is_none();
        let stale_global = local.is_some_and(|local| {
            (global.is_added()
                && **global == GlobalTransform::IDENTITY
                && **local != Transform::IDENTITY
                && is_root)
                || (local.is_changed() && !global.is_changed())
        });
        if !stale_global {
            return global.to_matrix();
        }
    }
    local.map_or(Mat4::IDENTITY, |transform| transform.to_matrix())
}

fn resolve_local_bounds(
    local_aabb: Option<&Aabb>,
    mesh_id: AssetId<Mesh>,
    mesh_assets: &Assets<Mesh>,
) -> Option<(Vec3, Vec3)> {
    if let Some(aabb) = local_aabb {
        return Some((Vec3::from(aabb.center), Vec3::from(aabb.half_extents)));
    }
    let aabb = mesh_assets.get(mesh_id)?.get_aabb()?;
    Some((Vec3::from(aabb.center), Vec3::from(aabb.half_extents)))
}

fn quantize_vec3(value: Vec3, quantum: f32) -> [i64; 3] {
    [
        quantize_scalar_i64(value.x, 1.0 / quantum),
        quantize_scalar_i64(value.y, 1.0 / quantum),
        quantize_scalar_i64(value.z, 1.0 / quantum),
    ]
}

fn quantize_dir(dir: Vec3) -> [i16; 3] {
    let q = |c: f32| {
        if c.is_finite() {
            (c.clamp(-1.0, 1.0) * CAMERA_DIR_QUANTUM).round() as i16
        } else {
            0
        }
    };
    [q(dir.x), q(dir.y), q(dir.z)]
}

fn quantize_scalar_i64(value: f32, inv_quantum: f32) -> i64 {
    if value.is_finite() {
        let scaled = (f64::from(value) * f64::from(inv_quantum)).round();
        scaled.clamp(i64::MIN as f64, i64::MAX as f64) as i64
    } else {
        0
    }
}
