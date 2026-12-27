//! Reference-counted edge mesh cache and variant lifecycle state.

use std::collections::{HashMap, HashSet};

use bevy::prelude::*;
use viewport_protocol::SceneAnchor;

use super::EdgeOverlayStats;
use super::feature_edges::{EdgeSegmentBudget, extract_feature_edges};
use super::mesh;
use super::ranking::QuantizedCameraSignature;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum EdgeCacheVariant {
    Wireframe,
    Feature { crease_angle_deg: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EdgeOverlayMode {
    Disabled,
    Wireframe,
    Feature { crease_angle_deg: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AssetInvalidationKind {
    Modified,
    Removed,
}

#[derive(Debug, Clone)]
pub(super) struct CachedEdgeMesh {
    pub(super) handle: Handle<Mesh>,
    pub(super) segment_count: usize,
    pub(super) boundary_count: usize,
    pub(super) non_manifold_count: usize,
    pub(super) crease_count: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct EdgeSegmentCounts {
    pub(super) total: usize,
    pub(super) boundary: usize,
    pub(super) non_manifold: usize,
    pub(super) crease: usize,
}

impl EdgeSegmentCounts {
    #[must_use]
    pub(super) fn from_cached(cached: Option<&CachedEdgeMesh>) -> Self {
        match cached {
            Some(entry) => Self {
                total: entry.segment_count,
                boundary: entry.boundary_count,
                non_manifold: entry.non_manifold_count,
                crease: entry.crease_count,
            },
            None => Self::default(),
        }
    }
}

/// Cached edge geometry keyed by source [`AssetId<Mesh>`] with explicit
/// per-entity consumer reference counting.
///
/// Stores entries for at most one active [`EdgeCacheVariant`] at a time so
/// switching modes or crease angles evicts stale variants immediately. Both
/// positive (`Some`) and negative (`None`) extraction outcomes are reference-
/// counted and evicted only when the last referencing consumer unbinds or
/// retargets, or when the underlying mesh asset changes.
#[derive(Resource, Debug)]
pub(in crate::viewport::presentation) struct EdgeOverlayCache {
    pub(super) active_variant: Option<EdgeCacheVariant>,
    pub(super) meshes: HashMap<AssetId<Mesh>, Option<CachedEdgeMesh>>,
    pub(super) entity_meshes: HashMap<Entity, AssetId<Mesh>>,
    pub(super) mesh_consumers: HashMap<AssetId<Mesh>, usize>,
    pub(super) entity_segments: HashMap<Entity, EdgeSegmentCounts>,
    pub(super) last_total_requested_segments: usize,
    pub(super) last_mode: Option<EdgeOverlayMode>,
    pub(super) last_budget_active: bool,
    pub(super) last_budget_scale: f32,
    pub(super) last_hovered_anchor: Option<SceneAnchor>,
    pub(super) last_projection_generation: Option<u64>,
    pub(super) last_camera_signature: Option<QuantizedCameraSignature>,
    pub(super) grouped_outline_entity: Option<Entity>,
    pub(super) grouped_outline_mesh: Option<Handle<Mesh>>,
    pub(super) last_grouped_outline_boxes: Vec<[u32; 6]>,
    pub(super) budget: EdgeSegmentBudget,
}

impl Default for EdgeOverlayCache {
    fn default() -> Self {
        Self {
            active_variant: None,
            meshes: HashMap::new(),
            entity_meshes: HashMap::new(),
            mesh_consumers: HashMap::new(),
            entity_segments: HashMap::new(),
            last_total_requested_segments: 0,
            last_mode: None,
            last_budget_active: false,
            last_budget_scale: 1.0,
            last_hovered_anchor: None,
            last_projection_generation: None,
            last_camera_signature: None,
            grouped_outline_entity: None,
            grouped_outline_mesh: None,
            last_grouped_outline_boxes: Vec::new(),
            budget: EdgeSegmentBudget::default(),
        }
    }
}

impl EdgeOverlayCache {
    /// Binds `entity` to `mesh_id`, updating reference counts and evicting any
    /// previously bound mesh only when its consumer count reaches zero.
    pub(super) fn bind_consumer(&mut self, entity: Entity, mesh_id: AssetId<Mesh>) {
        if let Some(previous) = self.entity_meshes.insert(entity, mesh_id) {
            if previous == mesh_id {
                return;
            }
            *self.mesh_consumers.entry(mesh_id).or_insert(0) += 1;
            self.decrement_consumer(previous);
        } else {
            *self.mesh_consumers.entry(mesh_id).or_insert(0) += 1;
        }
    }

    /// Removes `entity`'s consumer binding and evicts its cached mesh entry
    /// only when its reference count drops to zero. Returns `true` if `entity`
    /// was previously bound.
    pub(super) fn unbind_consumer(&mut self, entity: Entity) -> bool {
        let Some(mesh_id) = self.entity_meshes.remove(&entity) else {
            return false;
        };
        self.decrement_consumer(mesh_id);
        true
    }

    /// Invalidates cached edge geometry for a modified or removed source mesh.
    ///
    /// Returns `true` when at least one live consumer currently references
    /// `mesh_id`. Live consumer counts are preserved on modification so shared
    /// meshes re-extract once without losing refcount integrity.
    pub(super) fn invalidate_asset(
        &mut self,
        mesh_id: AssetId<Mesh>,
        kind: AssetInvalidationKind,
    ) -> bool {
        self.meshes.remove(&mesh_id);
        let live_consumers = self.mesh_consumers.get(&mesh_id).copied().unwrap_or(0);
        if kind == AssetInvalidationKind::Removed && live_consumers == 0 {
            self.mesh_consumers.remove(&mesh_id);
        }
        live_consumers > 0
    }

    /// Clears all variant-scoped mesh entries and consumer bindings when
    /// switching edge presentation modes or crease angles.
    pub(super) fn clear_variant(&mut self) {
        self.meshes.clear();
        self.entity_meshes.clear();
        self.mesh_consumers.clear();
        self.entity_segments.clear();
    }

    /// Reconciles stale consumer bindings for entities that lost their USD
    /// source markers without removing [`Mesh3d`].
    pub(super) fn reconcile_consumers(&mut self, live_entities: &HashSet<Entity>) {
        let stale: Vec<Entity> = self
            .entity_meshes
            .keys()
            .copied()
            .filter(|entity| !live_entities.contains(entity))
            .collect();
        for entity in stale {
            self.unbind_consumer(entity);
            self.entity_segments.remove(&entity);
        }
    }

    fn decrement_consumer(&mut self, mesh_id: AssetId<Mesh>) {
        match self.mesh_consumers.get_mut(&mesh_id) {
            Some(count) => {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.mesh_consumers.remove(&mesh_id);
                    self.meshes.remove(&mesh_id);
                }
            }
            None => {
                self.meshes.remove(&mesh_id);
            }
        }
    }
}

pub(super) fn edge_mesh_handle(
    source_mesh_id: AssetId<Mesh>,
    variant: EdgeCacheVariant,
    mesh_assets: &mut Assets<Mesh>,
    cache: &mut EdgeOverlayCache,
    stats: &mut EdgeOverlayStats,
) -> Option<CachedEdgeMesh> {
    if let Some(cached) = cache.meshes.get(&source_mesh_id) {
        return cached.clone();
    }

    let extracted = {
        let source_mesh = mesh_assets.get(source_mesh_id)?;
        match variant {
            EdgeCacheVariant::Wireframe => mesh::build_edge_mesh(source_mesh).map(|built| {
                let segment_count = built.indices().map_or(0, |indices| indices.len() / 2);
                (built, segment_count, 0, 0, 0)
            }),
            EdgeCacheVariant::Feature { crease_angle_deg } => {
                extract_feature_edges(source_mesh, crease_angle_deg).map(|extracted| {
                    let segment_count = extracted.segments.len();
                    (
                        extracted.mesh,
                        segment_count,
                        extracted.boundary_count,
                        extracted.non_manifold_count,
                        extracted.crease_count,
                    )
                })
            }
        }
    };

    let Some((edge_mesh, segment_count, boundary_count, non_manifold_count, crease_count)) =
        extracted
    else {
        cache.meshes.insert(source_mesh_id, None);
        return None;
    };

    let handle = mesh_assets.add(edge_mesh);
    let entry = CachedEdgeMesh {
        handle,
        segment_count,
        boundary_count,
        non_manifold_count,
        crease_count,
    };
    cache.meshes.insert(source_mesh_id, Some(entry.clone()));
    stats.mesh_builds += 1;
    Some(entry)
}
