//! Bounded ordinary color work admission, recovery and dependency audit.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};

use bevy::asset::AssetId;
use bevy::ecs::lifecycle::{Insert, Remove};
use bevy::ecs::observer::On;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::material::ProjectedSourceMaterial;

use super::{
    ColorWorkDiagnostics, MAX_PRESENTATION_ENTITIES_PER_UPDATE, PresentationOwner,
    SelectedRenderableProjection, SelectionBaseMaterial, SelectionColorOverride,
    SelectionColorOverrideState,
};
use crate::viewport::presentation::ProductMaterialOverride;

#[derive(Debug, Default, Clone)]
pub(super) struct ColorRefresh {
    cursor: Option<Entity>,
    running: bool,
    include_all: bool,
    repeat: Option<bool>,
}

impl ColorRefresh {
    pub(super) fn request_all(&mut self) {
        self.request(true);
    }

    pub(super) fn request_hover(&mut self) {
        self.request(false);
    }

    fn request(&mut self, include_all: bool) {
        if self.running {
            self.repeat = Some(self.repeat.unwrap_or(false) || include_all);
        } else {
            self.running = true;
            self.include_all = include_all;
            self.cursor = None;
        }
    }

    pub(super) fn is_pending(&self) -> bool {
        self.running
    }

    fn next(
        &mut self,
        applied: &BTreeSet<Entity>,
        selected: &BTreeSet<Entity>,
        hovered: &BTreeMap<Entity, u64>,
    ) -> Option<Entity> {
        if !self.running {
            return None;
        }
        // At most one restart at a completed pass. Never traverse a snapshot,
        // and never rewind because a source or hover request arrives mid-pass.
        for _ in 0..2 {
            let next_hover = match self.cursor {
                Some(cursor) => hovered.range((Excluded(cursor), Unbounded)).next(),
                None => hovered.first_key_value(),
            }
            .map(|(entity, _)| *entity);
            let next = [
                self.include_all
                    .then(|| next_member(applied, self.cursor))
                    .flatten(),
                self.include_all
                    .then(|| next_member(selected, self.cursor))
                    .flatten(),
                next_hover,
            ]
            .into_iter()
            .flatten()
            .min();
            if let Some(entity) = next {
                self.cursor = Some(entity);
                return Some(entity);
            }
            self.cursor = None;
            let Some(include_all) = self.repeat.take() else {
                self.running = false;
                break;
            };
            self.include_all = include_all;
        }
        None
    }
}

fn next_member(order: &BTreeSet<Entity>, cursor: Option<Entity>) -> Option<Entity> {
    match cursor {
        Some(entity) => order.range((Excluded(entity), Unbounded)).next().copied(),
        None => order.first().copied(),
    }
}

impl SelectionColorOverrideState {
    pub(super) fn begin_work_diagnostics(&mut self) {
        self.last_work = ColorWorkDiagnostics {
            source_notifications: std::mem::take(&mut self.source_notifications),
            hover_topology_notifications: std::mem::take(&mut self.hover_topology_notifications),
            hover_topology_relevant: std::mem::take(&mut self.hover_topology_relevant),
            coalesced_admissions: std::mem::take(&mut self.coalesced_admissions),
            ..Default::default()
        };
    }

    pub(super) fn finish_work_diagnostics(&mut self) {
        self.last_work.coalesced_admissions = self
            .last_work
            .coalesced_admissions
            .saturating_add(std::mem::take(&mut self.coalesced_admissions));
        self.last_work.backlog = self.source_refresh.len();
        self.last_work.refresh_pending = self.refresh.is_pending();
        self.last_work.hover_pending = self.hover_discovery.is_some()
            || self.hover_cleanup.is_some()
            || self.hover_topology_dirty;
    }

    pub(super) fn retire_pending_stage_work(&mut self) {
        self.source_refresh.clear();
        self.queued_source_refresh.clear();
        self.route_audit_cursor = None;
        self.priority_hover = None;
        self.refresh = ColorRefresh::default();
    }

    pub(super) fn enqueue(&mut self, entity: Entity) {
        if self.queued_source_refresh.contains(&entity) {
            return;
        }
        if self.source_refresh.len() >= MAX_PRESENTATION_ENTITIES_PER_UPDATE {
            // Every relevant candidate is represented by the live selected,
            // hovered or applied index. An overflow never loses that intent.
            self.coalesced_admissions = self.coalesced_admissions.saturating_add(1);
            self.refresh.request_all();
            return;
        }
        self.queued_source_refresh.insert(entity);
        self.source_refresh.push_back(entity);
    }

    fn pop_direct(&mut self) -> Option<Entity> {
        let entity = self.source_refresh.pop_front()?;
        self.queued_source_refresh.remove(&entity);
        self.last_work.direct_attempts += 1;
        Some(entity)
    }

    pub(super) fn take_color_work(
        &mut self,
        selected: &SelectedRenderableProjection,
        prefer_direct: bool,
    ) -> Option<Entity> {
        if let Some(entity) = self.priority_hover.take() {
            self.last_work.priority_attempts += 1;
            self.last_work.direct_attempts += 1;
            return Some(entity);
        }
        if prefer_direct && let Some(entity) = self.pop_direct() {
            return Some(entity);
        }
        if let Some(entity) = self.refresh.next(
            &self.applied_order,
            selected.renderable_order(),
            &self.hovered_meshes,
        ) {
            self.last_work.refresh_examined += 1;
            return Some(entity);
        }
        self.pop_direct()
    }

    /// Small contiguous selection deltas use the targeted lane. Missed or
    /// large generations are covered by the ordered union without copying it.
    pub(super) fn ingest_selection_delta(
        &mut self,
        previous: Option<u64>,
        selected: &SelectedRenderableProjection,
    ) {
        let generation = selected.generation();
        if previous == Some(generation) {
            return;
        }
        let changed = selected.changed_renderables();
        if previous.and_then(|previous| previous.checked_add(1)) != Some(generation)
            || changed.len() > MAX_PRESENTATION_ENTITIES_PER_UPDATE
        {
            self.last_work.coalesced_selection_deltas = changed.len();
            self.refresh.request_all();
            return;
        }
        for &entity in changed {
            self.last_work.selection_delta_examined += 1;
            self.enqueue(entity);
        }
    }

    /// Observer delivery is upstream O(E), but admission is O(1) expected per
    /// event and the FIFO cannot grow beyond the application budget. Overflow
    /// is an epoch, not an unbounded Vec or a dropped Changed query remainder.
    fn source_changed(&mut self, entity: Entity, selected: Option<&SelectedRenderableProjection>) {
        self.source_notifications = self.source_notifications.saturating_add(1);
        if self.applied_owners.contains_key(&entity)
            || self.is_hovered(entity)
            || selected.is_some_and(|selected| selected.renderables().contains(&entity))
        {
            self.enqueue(entity);
        }
    }

    pub(super) fn record_source(
        &mut self,
        entity: Entity,
        next: Option<AssetId<StandardMaterial>>,
    ) {
        match next {
            Some(id) => {
                self.source_routes.insert(entity, id);
            }
            None => {
                self.source_routes.remove(&entity);
            }
        }
    }

    /// One fair bounded audit replaces the ordinary asset-event consumer.
    /// A source event can expire or a handle can mutate in place; neither
    /// loses the actual dependency change. Derived/unrelated asset publication
    /// is not a request, and only a mismatched live binding queues work.
    pub(super) fn audit_source_routes(
        &mut self,
        meshes: &Query<(
            Entity,
            &mut MeshMaterial3d<StandardMaterial>,
            Option<&SelectionBaseMaterial>,
            Option<&SelectionColorOverride>,
            Option<&ProjectedSourceMaterial>,
            Option<&ProductMaterialOverride>,
        )>,
        assets: &Assets<StandardMaterial>,
        selection: &Handle<StandardMaterial>,
        hover: &Handle<StandardMaterial>,
        uniform: Option<&Handle<StandardMaterial>>,
    ) {
        for _ in 0..MAX_PRESENTATION_ENTITIES_PER_UPDATE {
            let next = next_member(&self.applied_order, self.route_audit_cursor);
            self.route_audit_cursor = next;
            let Some(entity) = next else {
                break;
            };
            self.last_work.audit_examined += 1;
            let current = meshes.get(entity).ok().is_some_and(
                |(_, binding, base, marker, source, product_override)| {
                    let Some(owner) = self.applied_owners.get(&entity) else {
                        return false;
                    };
                    let template = match owner {
                        PresentationOwner::Selection => selection,
                        PresentationOwner::Hover => hover,
                    };
                    let effective_source = product_override
                        .map(|override_mat| &override_mat.0)
                        .or_else(|| source.map(|projected| &projected.0));
                    let source_id = effective_source.map(Handle::id);
                    if source_id != self.source_routes.get(&entity).copied() {
                        return false;
                    }
                    match effective_source {
                        Some(source_handle) => {
                            let Some(base) = base.filter(|_| marker.is_some()) else {
                                return false;
                            };
                            let base_current = if product_override.is_some() {
                                base.0 == *source_handle
                            } else {
                                uniform.map_or_else(
                                    || base.0 == *source_handle,
                                    |template| {
                                        self.variants.binding_is_current(
                                            assets,
                                            source_handle,
                                            template,
                                            &base.0,
                                        )
                                    },
                                )
                            };
                            base_current
                                && self.variants.binding_is_current(
                                    assets,
                                    source_handle,
                                    template,
                                    &binding.0,
                                )
                        }
                        // Legacy meshes may already be bound to the template
                        // without an authored source or restoration marker.
                        None => binding.0 == *template,
                    }
                },
            );
            if !current {
                self.last_work.material_mismatches += 1;
                self.enqueue(entity);
            }
        }
    }
}

pub(in crate::viewport::navigation::selection) fn register_color_source_observers(app: &mut App) {
    app.add_observer(source_inserted)
        .add_observer(source_removed)
        .add_observer(product_override_inserted)
        .add_observer(product_override_removed)
        .add_observer(standard_inserted)
        .add_observer(standard_removed);
}

fn product_override_inserted(
    event: On<Insert<ProductMaterialOverride>>,
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<Res<SelectedRenderableProjection>>,
) {
    note_source(state, selected.as_deref(), event.entity);
}

fn product_override_removed(
    event: On<Remove<ProductMaterialOverride>>,
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<Res<SelectedRenderableProjection>>,
) {
    note_source(state, selected.as_deref(), event.entity);
}

fn source_inserted(
    event: On<Insert<ProjectedSourceMaterial>>,
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<Res<SelectedRenderableProjection>>,
) {
    note_source(state, selected.as_deref(), event.entity);
}

fn source_removed(
    event: On<Remove<ProjectedSourceMaterial>>,
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<Res<SelectedRenderableProjection>>,
) {
    note_source(state, selected.as_deref(), event.entity);
}

// A clipped entity returning to its ordinary binding must also be considered
// even if no selection or hover input changed. Ordinary color writes mutate the
// component in place and do not generate these owned binding Insert events.
fn standard_inserted(
    event: On<Insert<MeshMaterial3d<StandardMaterial>>>,
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<Res<SelectedRenderableProjection>>,
) {
    note_source(state, selected.as_deref(), event.entity);
}

fn standard_removed(
    event: On<Remove<MeshMaterial3d<StandardMaterial>>>,
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<Res<SelectedRenderableProjection>>,
) {
    note_source(state, selected.as_deref(), event.entity);
}

fn note_source(
    state: Option<ResMut<SelectionColorOverrideState>>,
    selected: Option<&SelectedRenderableProjection>,
    entity: Entity,
) {
    if let Some(mut state) = state {
        state.source_changed(entity, selected);
    }
}
