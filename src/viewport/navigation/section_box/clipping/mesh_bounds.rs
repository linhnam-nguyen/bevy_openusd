//! Shared mesh bounds proofs. Partial scans never authorize exclusion.
use std::collections::{BTreeMap, HashMap, HashSet};

use bevy::asset::{AssetEvent, AssetId, prelude::AssetChanged};
use bevy::ecs::system::SystemParam;
use bevy::prelude::*;

pub(super) const MAX_BOUND_VERTICES_PER_UPDATE: usize = 4_000_000;
const MAX_BOUND_JOBS_PER_UPDATE: usize = 256;
const BOUND_VERTEX_QUANTUM: usize = 1_000_000;
type Bounds = (Vec3, Vec3);

#[derive(SystemParam)]
pub(super) struct MeshBoundsSources<'w, 's> {
    meshes: Option<Res<'w, Assets<Mesh>>>,
    events: Option<MessageReader<'w, 's, AssetEvent<Mesh>>>,
    changed: Query<'w, 's, &'static Mesh3d, AssetChanged<Mesh3d>>,
    cache: Local<'s, MeshBoundsCache>,
}

impl MeshBoundsSources<'_, '_> {
    pub(super) fn invalidate(&mut self) -> HashSet<AssetId<Mesh>> {
        let mut dirty: HashSet<_> = self.changed.iter().map(|mesh| mesh.0.id()).collect();
        if let Some(events) = self.events.as_mut() {
            for event in events.read() {
                match event {
                    AssetEvent::Added { id }
                    | AssetEvent::Modified { id }
                    | AssetEvent::Removed { id }
                    | AssetEvent::LoadedWithDependencies { id } => {
                        dirty.insert(*id);
                    }
                    _ => {}
                }
            }
        }
        for id in &dirty {
            self.cache.invalidate(*id);
        }
        dirty
    }

    /// The frame fence detected a mutation after normal asset-event publication.
    /// No old partial or completed proof may authorize the next classification.
    pub(super) fn invalidate_tracked(&mut self) -> Vec<AssetId<Mesh>> {
        let ids: Vec<_> = self.cache.users.keys().copied().collect();
        for &id in &ids {
            self.cache.invalidate(id);
        }
        ids
    }

    pub(super) fn retire(&mut self) {
        self.cache.clear();
        if let Some(events) = self.events.as_mut() {
            for _ in events.read() {}
        }
    }

    pub(super) fn users(&self, id: AssetId<Mesh>) -> impl Iterator<Item = Entity> + '_ {
        self.cache.users.get(&id).into_iter().flatten().copied()
    }

    pub(super) fn tracked_entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.cache.occurrence_assets.keys().copied()
    }

    pub(super) fn track(&mut self, entity: Entity, id: Option<AssetId<Mesh>>) {
        self.cache.track(entity, id);
    }

    pub(super) fn qualified(&self, id: AssetId<Mesh>) -> Option<Bounds> {
        self.cache.qualified(id)
    }

    /// Rotate current jobs in bounded quanta. A pending proof
    /// does not cause occurrence work until its classification can change.
    pub(super) fn advance_pending(&mut self, budget: &mut usize) -> BoundsProgress {
        let mut progress = BoundsProgress::default();
        for _ in 0..MAX_BOUND_JOBS_PER_UPDATE {
            if *budget == 0 {
                break;
            }
            let Some((_, id)) = self.cache.pending.pop_first() else {
                break;
            };
            self.cache.pending_by_asset.remove(&id);
            progress.attempts += 1;
            let mesh = self.meshes.as_deref().and_then(|assets| assets.get(id));
            let mut quantum = (*budget).min(BOUND_VERTEX_QUANTUM);
            let available = quantum;
            self.cache.prepare(id, mesh, &mut quantum);
            *budget -= available - quantum;
            if self.cache.qualified(id).is_some() {
                progress.completed.push(id);
            }
        }
        progress.pending = self.cache.pending.len();
        progress
    }
}

#[derive(Default)]
pub(super) struct BoundsProgress {
    pub(super) completed: Vec<AssetId<Mesh>>,
    pub(super) attempts: usize,
    pub(super) pending: usize,
}

#[derive(Default)]
struct MeshBoundsCache {
    entries: HashMap<AssetId<Mesh>, Entry>,
    // Only current volume users are indexed. Last-user removal cancels proof
    // and pending work; asset events never need to enumerate unrelated meshes.
    users: HashMap<AssetId<Mesh>, HashSet<Entity>>,
    occurrence_assets: HashMap<Entity, AssetId<Mesh>>,
    pending: BTreeMap<u64, AssetId<Mesh>>,
    pending_by_asset: HashMap<AssetId<Mesh>, u64>,
    next_serial: u64,
}

enum Entry {
    Pending(Scan),
    Qualified(Bounds),
    Invalid,
    Unavailable,
}

struct Scan {
    count: usize,
    next: usize,
    min: Vec3,
    max: Vec3,
}

impl Scan {
    fn new(count: usize) -> Self {
        Self {
            count,
            next: 0,
            min: Vec3::splat(f32::INFINITY),
            max: Vec3::splat(f32::NEG_INFINITY),
        }
    }

    fn advance(mut self, positions: &[[f32; 3]], budget: &mut usize) -> Entry {
        if positions.is_empty() || positions.len() != self.count {
            return Entry::Invalid;
        }
        let count = (self.count - self.next).min(*budget);
        let end = self.next + count;
        *budget -= count;
        for &position in &positions[self.next..end] {
            let point = Vec3::from_array(position);
            if !point.is_finite() {
                return Entry::Invalid;
            }
            self.min = self.min.min(point);
            self.max = self.max.max(point);
        }
        self.next = end;
        if self.next != self.count {
            return Entry::Pending(self);
        }
        // Outward padding covers rounding in center/extent reconstruction.
        let center = self.min * 0.5 + self.max * 0.5;
        let padding = self.min.abs().max(self.max.abs()) * (4.0 * f32::EPSILON)
            + Vec3::splat(f32::MIN_POSITIVE);
        let half = self.max * 0.5 - self.min * 0.5 + padding;
        if center.is_finite() && half.is_finite() {
            Entry::Qualified((center, half))
        } else {
            Entry::Invalid
        }
    }
}

impl MeshBoundsCache {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    fn cancel(&mut self, id: AssetId<Mesh>) {
        if let Some(serial) = self.pending_by_asset.remove(&id) {
            self.pending.remove(&serial);
        }
    }

    fn schedule(&mut self, id: AssetId<Mesh>) {
        if self.pending_by_asset.contains_key(&id) {
            return;
        }
        let serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1);
        self.pending.insert(serial, id);
        self.pending_by_asset.insert(id, serial);
    }

    fn remove(&mut self, id: &AssetId<Mesh>) {
        self.entries.remove(id);
        self.cancel(*id);
    }

    fn invalidate(&mut self, id: AssetId<Mesh>) {
        self.entries.remove(&id);
        // Keep the existing FIFO position when an in-flight job is superseded.
        if self.users.contains_key(&id) {
            self.schedule(id);
        }
    }

    fn track(&mut self, entity: Entity, id: Option<AssetId<Mesh>>) {
        let old = self.occurrence_assets.get(&entity).copied();
        if old == id {
            return;
        }
        if let Some(old) = self.occurrence_assets.remove(&entity) {
            let empty = self.users.get_mut(&old).is_some_and(|users| {
                users.remove(&entity);
                users.is_empty()
            });
            if empty {
                self.users.remove(&old);
                self.remove(&old);
            }
        }
        if let Some(id) = id {
            self.occurrence_assets.insert(entity, id);
            self.users.entry(id).or_default().insert(entity);
            if !self.entries.contains_key(&id) {
                self.schedule(id);
            }
        }
    }

    pub(super) fn qualified(&self, id: AssetId<Mesh>) -> Option<Bounds> {
        match self.entries.get(&id)? {
            Entry::Qualified(bounds) => Some(*bounds),
            _ => None,
        }
    }

    pub(super) fn prepare(&mut self, id: AssetId<Mesh>, mesh: Option<&Mesh>, budget: &mut usize) {
        self.cancel(id);
        if matches!(
            self.entries.get(&id),
            Some(Entry::Qualified(_) | Entry::Invalid)
        ) {
            return;
        }
        // Missing and CPU-unreadable assets wait for a relevant asset event.
        // Neither is a permanent invalidity.
        let Some(mesh) = mesh else {
            self.entries.insert(id, Entry::Unavailable);
            return;
        };
        let positions = match mesh.try_attribute_option(Mesh::ATTRIBUTE_POSITION) {
            Ok(Some(attribute)) => match attribute.as_float3() {
                Some(positions) => positions,
                None => {
                    self.entries.insert(id, Entry::Invalid);
                    return;
                }
            },
            Ok(None) => {
                self.entries.insert(id, Entry::Invalid);
                return;
            }
            Err(_) => {
                self.entries.insert(id, Entry::Unavailable);
                return;
            }
        };
        let scan = match self.entries.remove(&id) {
            Some(Entry::Pending(scan)) if scan.count == positions.len() => scan,
            _ => Scan::new(positions.len()),
        };
        let entry = scan.advance(positions, budget);
        if matches!(entry, Entry::Pending(_)) {
            self.schedule(id);
        }
        self.entries.insert(id, entry);
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/section_box/mesh_bounds_tests.rs"]
mod tests;
