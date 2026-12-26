//! Material variant ownership, asset invalidation and dependency recovery.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy::asset::{AssetId, Assets, Handle};
use bevy::ecs::lifecycle::{Insert, Remove};
use bevy::ecs::observer::On;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::{App, Color, Entity, Mesh3d, ResMut};
use usd_bevy::route::material::{MaterialBindingOverride, ProjectedSourceMaterial};

use super::{
    SectionClipMaterial, SectionClipProjectionState, SurfacePresentationUniform, SurfaceVariantKey,
};
use crate::viewport::presentation::ProductMaterialOverride;

type MaterialId = AssetId<StandardMaterial>;

/// Immutable last successful authored representation, never published as a
/// source material or restored into ProjectedSourceMaterial. The cache key
/// retains its identity when the requested authoritative handle is missing.
#[derive(Clone, Debug)]
pub(super) struct RetainedAuthored {
    pub(super) serial: u64,
    pub(super) material: Arc<StandardMaterial>,
}

fn dependencies(key: SurfaceVariantKey) -> impl Iterator<Item = MaterialId> {
    [
        Some(key.authored),
        (key.route != key.authored).then_some(key.route),
    ]
    .into_iter()
    .flatten()
}

/// The accepted policy of a shared material; the authored snapshot remains
/// in retained_sources. This proof has exactly the prepared key's lifetime.
#[derive(Debug)]
struct PreparedSurface {
    revisions: (u64, u64, u64),
    route_color: Option<Color>,
    surface: SurfacePresentationUniform,
}

#[derive(Debug, Default)]
pub(super) struct SurfaceDependencies {
    // Only assets referenced by resident cache keys need revision state.
    revisions: HashMap<MaterialId, (usize, u64)>,
    prepared: HashMap<SurfaceVariantKey, PreparedSurface>,
    global_revision: u64,
    active: HashMap<MaterialId, HashSet<Entity>>,
    waiting: HashMap<MaterialId, HashSet<Entity>>,
    waiting_entities: HashMap<Entity, SurfaceVariantKey>,
}

impl SurfaceDependencies {
    fn revisions(&self, key: SurfaceVariantKey) -> (u64, u64, u64) {
        let revision = |id| self.revisions.get(&id).map_or(0, |(_, revision)| *revision);
        (
            self.global_revision,
            revision(key.authored),
            revision(key.route),
        )
    }

    pub(super) fn stale(&self, key: SurfaceVariantKey) -> bool {
        self.prepared.get(&key).map(|proof| proof.revisions) != Some(self.revisions(key))
    }

    pub(super) fn record_prepared(
        &mut self,
        key: SurfaceVariantKey,
        route_color: Option<Color>,
        surface: SurfacePresentationUniform,
    ) {
        if !self.prepared.contains_key(&key) {
            for id in dependencies(key) {
                self.revisions.entry(id).or_default().0 += 1;
            }
        }
        let revisions = self.revisions(key);
        self.prepared.insert(
            key,
            PreparedSurface {
                revisions,
                route_color,
                surface,
            },
        );
    }

    pub(super) fn accepted_policy(
        &self,
        key: SurfaceVariantKey,
    ) -> Option<(Option<Color>, SurfacePresentationUniform)> {
        self.prepared
            .get(&key)
            .map(|proof| (proof.route_color, proof.surface))
    }

    pub(super) fn active_users(&self, id: MaterialId) -> impl Iterator<Item = Entity> + '_ {
        self.active.get(&id).into_iter().flatten().copied()
    }

    fn remove_prepared(&mut self, key: SurfaceVariantKey) {
        if self.prepared.remove(&key).is_some() {
            for id in dependencies(key) {
                if let Some((count, _)) = self.revisions.get_mut(&id) {
                    *count -= 1;
                    if *count == 0 {
                        self.revisions.remove(&id);
                    }
                }
            }
        }
    }

    pub(super) fn wait_for(&mut self, entity: Entity, key: SurfaceVariantKey) {
        self.clear_waiter(entity);
        self.waiting_entities.insert(entity, key);
        for id in dependencies(key) {
            self.waiting.entry(id).or_default().insert(entity);
        }
    }

    pub(super) fn clear_waiter(&mut self, entity: Entity) {
        if let Some(key) = self.waiting_entities.remove(&entity) {
            for id in dependencies(key) {
                remove_user(&mut self.waiting, id, entity);
            }
        }
    }

    pub(super) fn waiting_key(&self, entity: Entity) -> Option<SurfaceVariantKey> {
        self.waiting_entities.get(&entity).copied()
    }

    pub(super) fn clear_waiters(&mut self) {
        self.waiting.clear();
        self.waiting_entities.clear();
    }
}

fn remove_user(map: &mut HashMap<MaterialId, HashSet<Entity>>, id: MaterialId, entity: Entity) {
    if let Some(users) = map.get_mut(&id) {
        users.remove(&entity);
        if users.is_empty() {
            map.remove(&id);
        }
    }
}

impl SectionClipProjectionState {
    pub(super) fn retained_source(&self, entity: Entity) -> Option<RetainedAuthored> {
        self.active_materials
            .get(&entity)
            .and_then(|key| self.retained_sources.get(key))
            .cloned()
    }

    pub(super) fn remember_source(
        &mut self,
        key: SurfaceVariantKey,
        source: &StandardMaterial,
        recovery: Option<&RetainedAuthored>,
        source_changed: bool,
    ) {
        if let Some(recovery) = recovery {
            self.retained_sources.insert(key, recovery.clone());
        } else if source_changed || !self.retained_sources.contains_key(&key) {
            self.next_snapshot = self
                .next_snapshot
                .checked_add(1)
                .expect("surface representation identity exhausted");
            self.retained_sources.insert(
                key,
                RetainedAuthored {
                    serial: self.next_snapshot,
                    material: Arc::new(source.clone()),
                },
            );
        }
    }

    pub(super) fn bind_wrapped(&mut self, entity: Entity, key: SurfaceVariantKey) {
        self.active_entities.insert(entity);
        let previous = self.active_materials.insert(entity, key);
        if previous == Some(key) {
            return;
        }
        if let Some(previous) = previous {
            self.release_variant(entity, previous);
        }
        *self.active_variant_users.entry(key).or_default() += 1;
        for id in dependencies(key) {
            self.dependencies
                .active
                .entry(id)
                .or_default()
                .insert(entity);
        }
        // A scheduled retirement key remains deduplicated until its bounded
        // check. A live logical user cancels deletion even before that check.
    }

    fn release_variant(&mut self, entity: Entity, key: SurfaceVariantKey) {
        for id in dependencies(key) {
            remove_user(&mut self.dependencies.active, id, entity);
        }
        let Some(users) = self.active_variant_users.get_mut(&key) else {
            debug_assert!(false, "a bound variant must have a logical user");
            return;
        };
        if *users > 1 {
            *users -= 1;
        } else {
            self.active_variant_users.remove(&key);
            self.retire_unowned_variant(key);
        }
    }

    /// Prepared variants rejected at commit have no logical user yet. They
    /// enter the same deduplicated retirement queue as released variants.
    pub(super) fn retire_unowned_variant(&mut self, key: SurfaceVariantKey) {
        if !self.active_variant_users.contains_key(&key) && self.retired_variants.insert(key) {
            self.retirement_queue.push_back(key);
        }
    }

    pub(super) fn forget_wrapped(&mut self, entity: Entity) -> bool {
        self.active_entities.remove(&entity);
        if let Some(key) = self.active_materials.remove(&entity) {
            self.release_variant(entity, key);
        }
        self.clipped_entities.remove(&entity)
    }

    pub(super) fn prune_retired_variants(
        &mut self,
        assets: &mut Assets<SectionClipMaterial>,
        budget: usize,
    ) -> usize {
        let mut examined = 0;
        // The set is the membership index for the physical FIFO, including a
        // reactivated key awaiting its check. No tombstones or duplicate keys.
        for _ in 0..budget.min(self.retirement_queue.len()) {
            let Some(key) = self.retirement_queue.pop_front() else {
                break;
            };
            examined += 1;
            if self.active_variant_users.contains_key(&key) {
                self.retired_variants.remove(&key);
                continue;
            }
            if self.material_cache.get(&key).is_some_and(|handle| {
                matches!(handle, Handle::Strong(strong) if std::sync::Arc::strong_count(strong) > 1)
            }) {
                self.retirement_queue.push_back(key);
                continue;
            }
            if let Some(handle) = self.material_cache.remove(&key) {
                assets.remove(handle.id());
            }
            self.dependencies.remove_prepared(key);
            self.retained_sources.remove(&key);
            self.retired_variants.remove(&key);
        }
        examined
    }

    /// Invalidation of a small dependency fan-out is targeted. Large shared
    /// tint/material updates join the coalesced membership sweep rather than
    /// scanning or allocating every affected entity in the event frame.
    pub(super) fn invalidate_all_assets(&mut self) {
        self.dependencies.global_revision = self.dependencies.global_revision.wrapping_add(1);
        self.refresh.request();
    }

    pub(super) fn invalidate_assets(
        &mut self,
        ids: impl IntoIterator<Item = MaterialId>,
        budget: usize,
    ) -> usize {
        let mut remaining = budget;
        for id in ids {
            if let Some((_, revision)) = self.dependencies.revisions.get_mut(&id) {
                *revision = revision.wrapping_add(1);
            }
            let active = self.dependencies.active.get(&id);
            let waiting = self.dependencies.waiting.get(&id);
            let count = active.map_or(0, HashSet::len) + waiting.map_or(0, HashSet::len);
            if count > remaining {
                self.refresh.request();
            } else {
                self.pending.extend(
                    active
                        .into_iter()
                        .flatten()
                        .chain(waiting.into_iter().flatten())
                        .copied(),
                );
                remaining -= count;
            }
        }
        budget - remaining
    }
}

/// Observe actual material-route transitions instead of scanning all meshes
/// with a non-archetypal Changed filter on every presentation update.
pub(crate) fn register_surface_observers(app: &mut App) {
    app.add_observer(source_inserted)
        .add_observer(source_removed)
        .add_observer(product_override_inserted)
        .add_observer(product_override_removed)
        .add_observer(standard_inserted)
        .add_observer(standard_removed)
        .add_observer(claim_inserted)
        .add_observer(claim_removed)
        .add_observer(mesh_inserted);
}

fn product_override_inserted(
    event: On<Insert<ProductMaterialOverride>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_relevant(&mut projection, event.entity);
}

fn product_override_removed(
    event: On<Remove<ProductMaterialOverride>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_relevant(&mut projection, event.entity);
}

fn enqueue_relevant(projection: &mut SectionClipProjectionState, entity: Entity) {
    if projection.active_entities.contains(&entity)
        || (projection.last_effect_enabled && projection.selected_meshes.contains(&entity))
    {
        projection.pending.extend([entity]);
    }
}

fn source_inserted(
    event: On<Insert<ProjectedSourceMaterial>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_relevant(&mut projection, event.entity);
}

fn source_removed(
    event: On<Remove<ProjectedSourceMaterial>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_relevant(&mut projection, event.entity);
}

fn enqueue_binding_change(projection: &mut SectionClipProjectionState, entity: Entity) {
    if projection.committing_surface != Some(entity) {
        enqueue_relevant(projection, entity);
    }
}

fn standard_inserted(
    event: On<Insert<MeshMaterial3d<StandardMaterial>>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_binding_change(&mut projection, event.entity);
}

fn mesh_inserted(event: On<Insert<Mesh3d>>, mut projection: ResMut<SectionClipProjectionState>) {
    enqueue_relevant(&mut projection, event.entity);
}

fn standard_removed(
    event: On<Remove<MeshMaterial3d<StandardMaterial>>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_binding_change(&mut projection, event.entity);
}

fn claim_inserted(
    event: On<Insert<MaterialBindingOverride>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_binding_change(&mut projection, event.entity);
}

fn claim_removed(
    event: On<Remove<MaterialBindingOverride>>,
    mut projection: ResMut<SectionClipProjectionState>,
) {
    enqueue_binding_change(&mut projection, event.entity);
}
