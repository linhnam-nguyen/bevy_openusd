//! Commit surface bindings and logical material ownership at the same ECS boundary.

use std::sync::Arc;

use bevy::asset::{AssetId, Assets, Handle};
use bevy::ecs::world::{EntityRef, EntityWorldMut};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::{Entity, Mat4, Mesh, Mesh3d, Mut, World};
use usd_bevy::route::material::{MaterialBindingOverride, ProjectedSourceMaterial};

use super::super::super::selection::{
    HoveredTarget, SelectedRenderableProjection, SelectedTargets, SelectionBaseMaterial,
    SelectionBoundaryFallback, SelectionColorOverride,
};
use super::super::SectionBoxState;
use super::support::{
    ComposedClipRoute, SurfaceMaterialPlan, authored_handle, clear_recovered_clip_diagnostics,
};
use super::{
    InspectionTransparency, SectionClipDiagnostics, SectionClipMaterial,
    SectionClipPresentationKey, SectionClipProjectionState, SectionClipUnderlyingMaterial,
    SurfaceVariantKey,
};
use crate::viewport::presentation::material::{PreparedOrdinaryVariant, matches_material_snapshot};
use crate::viewport::presentation::{ProductMaterialOverride, ViewerSettingsState};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::visualization::{DisplayToggles, OriginalRenderMaterial};
use crate::viewport::stage::StageInfo;

/// The frame's authority is compact: no selection or scene membership clone.
/// The same exclusive overlay slot owns preparation and publication, but
/// component observers can still change any of these inputs synchronously.
#[derive(Clone, PartialEq)]
pub(super) struct SurfaceFrameSnapshot {
    activation: Option<u64>,
    source_stage: Option<(u64, u64)>,
    source_revision: Option<u64>,
    section: Option<(u64, bool, bool, Mat4)>,
    crop: Option<(u64, bool, Mat4)>,
    selection_revision: Option<u64>,
    projection_generation: Option<u64>,
    scene: Option<(u64, u64)>,
    presentation: Option<SectionClipPresentationKey>,
}

impl SurfaceFrameSnapshot {
    pub(super) fn capture(world: &World) -> Self {
        let activation = world
            .get_resource::<StageInfo>()
            .map(|stage| stage.activation_generation);
        let live = world.get_non_send::<usd_bevy::LiveStage>();
        let presentation = world
            .get_resource::<ViewerSettingsState>()
            .zip(world.get_resource::<DisplayToggles>())
            .map(|(settings, toggles)| {
                let selection = settings.selection();
                let mode = toggles.renderer.render_mode;
                SectionClipPresentationKey {
                    render_mode: mode,
                    selection_color_enabled: selection.color_change_enabled,
                    boundary_fallback_revision: world
                        .get_resource::<SelectionBoundaryFallback>()
                        .map_or(0, |fallback| fallback.revision()),
                    selection_color: selection.selection_color,
                    hover_color_enabled: selection.hover_color_change_enabled,
                    hover_color: selection.hover_color,
                    hovered_anchor: world
                        .get_resource::<HoveredTarget>()
                        .and_then(|hover| hover.anchor.clone()),
                    inspection_opacity_bits: world
                        .get_resource::<InspectionTransparency>()
                        .zip(activation)
                        .and_then(|(inspection, generation)| inspection.opacity(generation, mode))
                        .map(f32::to_bits),
                }
            });
        Self {
            activation,
            source_stage: live.map(|stage| stage.stage_identity()),
            source_revision: live.map(|stage| stage.authoring_generation().0),
            section: world.get_resource::<SectionBoxState>().map(|state| {
                (
                    state.revision,
                    state.enabled,
                    state.visible,
                    state.transform.to_matrix(),
                )
            }),
            crop: world
                .get_resource::<super::super::crop::ViewportCrop>()
                .map(|crop| {
                    (
                        crop.box_pose.revision,
                        crop.enabled(),
                        crop.box_pose.transform.to_matrix(),
                    )
                }),
            selection_revision: world
                .get_resource::<SelectedTargets>()
                .map(|selected| selected.revision()),
            projection_generation: world
                .get_resource::<SelectedRenderableProjection>()
                .map(|selected| selected.generation()),
            scene: world
                .get_resource::<SceneAnchorIndex>()
                .map(|scene| (scene.revision(), scene.resident_binding_revision())),
            presentation,
        }
    }

    pub(super) fn is_current(&self, world: &World) -> bool {
        *self == Self::capture(world)
    }

    pub(super) fn stage_is_current(&self, world: &World) -> bool {
        self.activation
            == world
                .get_resource::<StageInfo>()
                .map(|stage| stage.activation_generation)
            && self.source_stage
                == world
                    .get_non_send::<usd_bevy::LiveStage>()
                    .map(|stage| stage.stage_identity())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SurfaceBindingSnapshot {
    mesh: Option<AssetId<Mesh>>,
    // Bitwise identity keeps the existing Eq contract even for nonfinite poses.
    world_transform: Option<[u32; 16]>,
    source: Option<AssetId<StandardMaterial>>,
    product_override: Option<AssetId<StandardMaterial>>,
    standard: Option<AssetId<StandardMaterial>>,
    wrapper: Option<AssetId<SectionClipMaterial>>,
    underlying: Option<AssetId<StandardMaterial>>,
    original: Option<AssetId<StandardMaterial>>,
    selection_base: Option<AssetId<StandardMaterial>>,
    selection_override: bool,
    claimed: bool,
    owns_wrapper: bool,
    pub(super) foreign: bool,
}

impl SurfaceBindingSnapshot {
    pub(super) fn capture(entity: &EntityRef<'_>) -> Self {
        let claim = entity.get::<MaterialBindingOverride>();
        let own =
            claim.is_some_and(|claim| claim.belongs_to::<MeshMaterial3d<SectionClipMaterial>>());
        Self {
            mesh: entity.get::<Mesh3d>().map(|mesh| mesh.0.id()),
            world_transform: entity
                .get::<bevy::prelude::GlobalTransform>()
                .map(|transform| transform.to_matrix().to_cols_array().map(f32::to_bits)),
            source: entity
                .get::<ProjectedSourceMaterial>()
                .map(|source| source.0.id()),
            product_override: entity
                .get::<ProductMaterialOverride>()
                .map(|override_mat| override_mat.0.id()),
            standard: entity
                .get::<MeshMaterial3d<StandardMaterial>>()
                .map(|material| material.0.id()),
            wrapper: entity
                .get::<MeshMaterial3d<SectionClipMaterial>>()
                .map(|material| material.0.id()),
            underlying: entity
                .get::<SectionClipUnderlyingMaterial>()
                .map(|material| material.0.id()),
            original: entity
                .get::<OriginalRenderMaterial>()
                .map(|material| material.0.id()),
            selection_base: entity
                .get::<SelectionBaseMaterial>()
                .map(|material| material.0.id()),
            selection_override: entity.contains::<SelectionColorOverride>(),
            claimed: own,
            owns_wrapper: own && claim.is_some_and(|claim| claim.is_active_on(entity)),
            foreign: !own && claim.is_some_and(|claim| claim.is_active_on(entity)),
        }
    }

    pub(super) fn matches_active(
        &self,
        projection: &SectionClipProjectionState,
        entity: Entity,
    ) -> bool {
        self.mesh.is_some()
            && self.owns_wrapper
            && !self.foreign
            && projection
                .active_materials
                .get(&entity)
                .and_then(|key| projection.material_cache.get(key))
                .is_some_and(|handle| self.wrapper == Some(handle.id()))
    }

    pub(super) fn matches_binding(
        &self,
        projection: &SectionClipProjectionState,
        entity: Entity,
    ) -> bool {
        self.matches_active(projection, entity) && self.standard.is_none()
    }
}

/// The prepared operation has no authority until its live route is validated.
/// No borrowed ECS reference or mutable asset is retained across the commit.
pub(super) struct SurfaceBindingTransition {
    entity: Entity,
    before: Option<SurfaceBindingSnapshot>,
    action: BindingAction,
}

enum BindingAction {
    Bind {
        plan: Arc<SurfaceMaterialPlan>,
        composed: ComposedClipRoute,
    },
    Release(Option<ReleaseMaterialPlan>),
    Removed,
}

impl SurfaceBindingTransition {
    pub(super) fn bind(
        entity: Entity,
        before: SurfaceBindingSnapshot,
        plan: Arc<SurfaceMaterialPlan>,
        composed: ComposedClipRoute,
    ) -> Self {
        Self {
            entity,
            before: Some(before),
            action: BindingAction::Bind { plan, composed },
        }
    }

    pub(super) fn release(
        entity: Entity,
        before: SurfaceBindingSnapshot,
        route: Option<ComposedClipRoute>,
        assets: &Assets<StandardMaterial>,
    ) -> Self {
        Self {
            entity,
            before: Some(before),
            action: BindingAction::Release(
                route.map(|route| ReleaseMaterialPlan::capture(route, assets)),
            ),
        }
    }

    pub(super) fn removed(entity: Entity) -> Self {
        Self {
            entity,
            before: None,
            action: BindingAction::Removed,
        }
    }

    fn prepared_key(&self) -> Option<SurfaceVariantKey> {
        match &self.action {
            BindingAction::Bind { plan, .. } => Some(plan.key),
            _ => None,
        }
    }

    /// The caller executes the batch exclusively in the original system slot.
    /// Revalidate even inside the batch: synchronous component observers can
    /// change a later entity's source, ownership or lifetime.
    pub(super) fn commit(mut self, world: &mut World, frame: &SurfaceFrameSnapshot) -> bool {
        let entity = self.entity;
        let key = self.prepared_key();
        // A geometry decision must not be published from an unaccepted binding.
        world
            .resource_mut::<SectionClipProjectionState>()
            .geometry_rejected
            .insert(entity);
        if !frame.stage_is_current(world) {
            retire_rejected(world, key);
            return false;
        }
        let Some(live) = snapshot(world, entity) else {
            let changed = forget_dead(world, entity);
            retire_rejected(world, key);
            return changed;
        };
        if live.foreign {
            // Never mutate the competing owner or its ordinary binding. The
            // local wrapper must stop drawing before its logical user is retired.
            set_committing(world, Some(entity));
            if let Ok(mut target) = world.get_entity_mut(entity) {
                target.remove::<(
                    MeshMaterial3d<SectionClipMaterial>,
                    SectionClipUnderlyingMaterial,
                )>();
            }
            set_committing(world, None);
            let mut diagnostics = world.resource_mut::<SectionClipDiagnostics>();
            diagnostics.foreign_owned_entities.insert(entity);
            diagnostics.unsupported_entities.insert(entity);
            drop(diagnostics);
            let changed = reject_live(world, entity, false);
            retire_rejected(world, key);
            return changed;
        }
        if self.before.is_some_and(|before| before != live) {
            // A newer source/binding already exists. Keep any still-valid old
            // ownership and revisit the latest state instead of applying stale work.
            let changed = reject_live(world, entity, true);
            retire_rejected(world, key);
            return changed;
        }
        if matches!(&self.action, BindingAction::Removed)
            && live.mesh.is_some()
            && live.wrapper.is_some()
        {
            // A removal event from an earlier component instance is obsolete.
            let changed = reject_live(world, entity, true);
            retire_rejected(world, key);
            return changed;
        }

        if !frame.is_current(world) || !self.action.dependencies_current(world) {
            let changed = reject_live(world, entity, true);
            retire_rejected(world, key);
            return changed;
        }
        let previous = BindingBackup::capture(world, entity);
        if let BindingAction::Release(Some(plan)) = &mut self.action {
            plan.prepare(world);
        }
        if !frame.is_current(world) || !self.action.dependencies_current(world) {
            let changed = reject_live(world, entity, true);
            retire_rejected(world, key);
            return changed;
        }

        let mut attempt = BindingAttempt {
            entity,
            expected: live,
            frame,
            action: Some(&self.action),
        };
        set_committing(world, Some(entity));
        let applied = match &self.action {
            BindingAction::Bind { plan, composed } => attempt.bind(world, &plan.handle, composed),
            BindingAction::Release(plan) => {
                attempt.release(world, plan.as_ref().map(|plan| &plan.composed))
            }
            BindingAction::Removed => {
                // Restore only the latest source for a remaining mesh, and
                // never replace an ordinary route already installed by its owner.
                let fallback = world.get_entity(entity).ok().and_then(|target| {
                    target
                        .get::<ProjectedSourceMaterial>()
                        .map(|source| source.0.clone())
                        .or_else(|| {
                            target
                                .get::<SectionClipUnderlyingMaterial>()
                                .map(|route| route.0.clone())
                        })
                });
                attempt.release(world, None)
                    && (attempt.expected.mesh.is_none()
                        || attempt.expected.standard.is_some()
                        || fallback
                            .as_ref()
                            .is_none_or(|handle| attempt.set_standard(world, Some(handle))))
            }
        };
        set_committing(world, None);

        // The expected snapshot is advanced BEFORE each write. An observer
        // that installs a newer route makes that comparison fail; no later
        // write, including recovery, may blindly overwrite that route.
        if !applied
            || !attempt.is_current(world)
            || !frame.is_current(world)
            || !self.action.dependencies_current(world)
        {
            if attempt.is_current(world) {
                if let Some(previous) = previous {
                    let same_stage = frame.stage_is_current(world);
                    // Recovery has its own current frame guard, not the
                    // obsolete request's dependencies. A second observer
                    // changing authority during recovery stops further writes.
                    let recovery_frame = SurfaceFrameSnapshot::capture(world);
                    let mut recovery = BindingAttempt {
                        entity,
                        expected: attempt.expected,
                        frame: &recovery_frame,
                        action: None,
                    };
                    previous.restore(world, &mut recovery, same_stage);
                }
            } else if let BindingAction::Bind { plan, composed } = &self.action {
                withdraw_rejected_wrapper(world, entity, live, &plan.handle, composed);
            }
            let changed = reject_live(world, entity, true);
            retire_rejected(world, key);
            return changed;
        }
        match &self.action {
            BindingAction::Bind { plan, .. } => {
                let wrote = world.resource_scope(
                    |world, mut projection: Mut<SectionClipProjectionState>| {
                        projection.observe_material_boundary(world);
                        let wrote = {
                            let mut assets = world.resource_mut::<Assets<SectionClipMaterial>>();
                            plan.publish(&mut projection, &mut assets)
                        };
                        // Only the pure publication above is an owned output write.
                        projection.acknowledge_clip_publication(world);
                        wrote
                    },
                );
                if wrote {
                    world
                        .resource_mut::<SectionClipDiagnostics>()
                        .work
                        .shared_variant_writes += 1;
                }
            }
            BindingAction::Release(Some(plan)) => plan.publish(world),
            _ => {}
        }
        // The ECS binding and the qualified shared asset are now the evidence
        // for the logical transition.
        let mut projection = world.resource_mut::<SectionClipProjectionState>();
        let changed = if let Some(key) = key {
            projection.bind_wrapped(entity, key);
            // The accepted geometric index covers either volume. Inspection
            // alone is still not a geometric/cap candidate.
            if key.clipped || key.cropped {
                projection.clipped_entities.insert(entity)
            } else {
                projection.clipped_entities.remove(&entity)
            }
        } else {
            projection.forget_wrapped(entity)
        };
        // Work was consumed by take_pending_work before preparation. Source/mesh
        // observers and deferred hover may have admitted genuine successor work.
        // Owned binding echoes are suppressed while committing; do not erase the
        // successor just because this physical transition succeeded.
        projection.geometry_rejected.remove(&entity);
        let accepted_binding = attempt.expected;
        if let BindingAction::Release(Some(plan)) = self.action
            && let Some(boundary) = projection.material_boundary.as_mut()
        {
            boundary.record_release(entity, accepted_binding, plan);
        }
        drop(projection);
        world
            .resource_mut::<SectionClipDiagnostics>()
            .work
            .committed += 1;
        changed
    }
}

impl BindingAction {
    fn dependencies_current(&self, world: &World) -> bool {
        match self {
            BindingAction::Bind { plan, .. } => {
                plan.is_current(world.resource::<Assets<StandardMaterial>>())
                    && plan.can_publish(
                        world.resource::<SectionClipProjectionState>(),
                        world.resource::<Assets<SectionClipMaterial>>(),
                    )
            }
            BindingAction::Release(Some(plan)) => {
                plan.is_current(world.resource::<Assets<StandardMaterial>>())
            }
            _ => true,
        }
    }
}

/// Release dependencies are captured during reconciliation, not after a
/// preceding entity's observer has had an opportunity to change the source.
/// Retain successful releases only through the exclusive frame's material fence.
#[derive(Debug)]
pub(super) struct ReleaseMaterialPlan {
    composed: ComposedClipRoute,
    dependencies: Vec<(AssetId<StandardMaterial>, Option<StandardMaterial>)>,
    reservations: Vec<PreparedOrdinaryVariant>,
}

impl ReleaseMaterialPlan {
    fn capture(composed: ComposedClipRoute, assets: &Assets<StandardMaterial>) -> Self {
        let mut dependencies = Vec::new();
        for handle in [
            Some(authored_handle(&composed)),
            Some(&composed.route),
            composed.selection_base.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !dependencies.iter().any(|(id, _)| *id == handle.id()) {
                dependencies.push((handle.id(), assets.get(handle).cloned()));
            }
        }
        Self {
            composed,
            dependencies,
            reservations: Vec::new(),
        }
    }

    pub(super) fn is_current(&self, assets: &Assets<StandardMaterial>) -> bool {
        self.dependencies
            .iter()
            .all(|(id, expected)| matches_material_snapshot(assets.get(*id), expected.as_ref()))
            && self.reservations.iter().all(|plan| plan.is_current(assets))
    }

    fn prepare(&mut self, world: &mut World) {
        let source = authored_handle(&self.composed).clone();
        world.resource_scope(|world, mut projection: Mut<SectionClipProjectionState>| {
            projection.observe_material_boundary(world);
            let mut assets = world.resource_mut::<Assets<StandardMaterial>>();
            let original_route = self.composed.route.clone();
            let plan = projection.ordinary_variants.prepare_isolated(
                &mut assets,
                &source,
                &original_route,
            );
            self.composed.route = plan.handle.clone();
            if let Some(base) = self.composed.selection_base.as_mut() {
                if *base == original_route {
                    *base = plan.handle.clone();
                } else {
                    let base_plan =
                        projection
                            .ordinary_variants
                            .prepare_isolated(&mut assets, &source, base);
                    *base = base_plan.handle.clone();
                    self.reservations.push(base_plan);
                }
            }
            self.reservations.push(plan);
            drop(assets);
            // prepare_isolated only allocates new, unbound assets. No existing
            // dependency is edited and no component callback runs in this borrow.
            projection.acknowledge_ordinary_allocation(world);
        });
        let allocations = self
            .reservations
            .iter()
            .filter(|plan| plan.newly_allocated())
            .count();
        world
            .resource_mut::<SectionClipDiagnostics>()
            .work
            .ordinary_variant_allocations += allocations;
    }

    fn publish(&self, world: &mut World) {
        let mut projection = world.resource_mut::<SectionClipProjectionState>();
        for plan in &self.reservations {
            projection.ordinary_variants.publish_isolated(plan);
        }
        drop(projection);
        let published = self
            .reservations
            .iter()
            .filter(|plan| plan.newly_allocated())
            .count();
        world
            .resource_mut::<SectionClipDiagnostics>()
            .work
            .ordinary_variant_publications += published;
    }
}

/// Checked physical writes shared by Bind, Release, and recovery. Each write
/// predicts its exact component result before invoking synchronous observers.
/// A mismatch is not rolled back: the new route belongs to another decision.
struct BindingAttempt<'a> {
    entity: Entity,
    expected: SurfaceBindingSnapshot,
    frame: &'a SurfaceFrameSnapshot,
    action: Option<&'a BindingAction>,
}

impl BindingAttempt<'_> {
    fn is_current(&self, world: &World) -> bool {
        snapshot(world, self.entity) == Some(self.expected)
    }

    fn qualified(&self, world: &World) -> bool {
        self.is_current(world)
            && self.frame.is_current(world)
            && self
                .action
                .is_none_or(|action| action.dependencies_current(world))
    }

    fn change(
        &mut self,
        world: &mut World,
        expected: SurfaceBindingSnapshot,
        write: impl FnOnce(&mut EntityWorldMut<'_>),
    ) -> bool {
        if !self.qualified(world) || self.expected.foreign {
            return false;
        }
        self.expected = expected;
        if let Ok(mut target) = world.get_entity_mut(self.entity) {
            write(&mut target);
        }
        self.qualified(world)
    }

    fn set_standard(
        &mut self,
        world: &mut World,
        handle: Option<&Handle<StandardMaterial>>,
    ) -> bool {
        let id = handle.map(Handle::id);
        if self.expected.standard == id {
            return self.qualified(world);
        }
        let expected = SurfaceBindingSnapshot {
            standard: id,
            ..self.expected
        };
        self.change(world, expected, |target| {
            if let Some(handle) = handle {
                target.insert(MeshMaterial3d(handle.clone()));
            } else {
                target.remove::<MeshMaterial3d<StandardMaterial>>();
            }
        })
    }

    fn bind(
        &mut self,
        world: &mut World,
        handle: &Handle<SectionClipMaterial>,
        composed: &ComposedClipRoute,
    ) -> bool {
        if self.expected.mesh.is_none() || self.expected.foreign {
            return false;
        }
        if self.expected.wrapper != Some(handle.id())
            || self.expected.underlying != Some(composed.route.id())
            || !self.expected.owns_wrapper
        {
            let expected = SurfaceBindingSnapshot {
                wrapper: Some(handle.id()),
                underlying: Some(composed.route.id()),
                claimed: true,
                owns_wrapper: true,
                foreign: false,
                ..self.expected
            };
            if !self.change(world, expected, |target| {
                target.insert((
                    MeshMaterial3d(handle.clone()),
                    SectionClipUnderlyingMaterial(composed.route.clone()),
                    MaterialBindingOverride::for_component::<MeshMaterial3d<SectionClipMaterial>>(),
                ));
            }) {
                return false;
            }
        }
        self.set_standard(world, None) && self.apply_metadata(world, composed)
    }

    fn release(&mut self, world: &mut World, route: Option<&ComposedClipRoute>) -> bool {
        if self.expected.wrapper.is_some() || self.expected.underlying.is_some() {
            let expected = SurfaceBindingSnapshot {
                wrapper: None,
                underlying: None,
                owns_wrapper: false,
                ..self.expected
            };
            if !self.change(world, expected, |target| {
                target.remove::<(
                    MeshMaterial3d<SectionClipMaterial>,
                    SectionClipUnderlyingMaterial,
                )>();
            }) {
                return false;
            }
        }
        if self.expected.claimed {
            let expected = SurfaceBindingSnapshot {
                claimed: false,
                owns_wrapper: false,
                ..self.expected
            };
            if !self.change(world, expected, |target| {
                target.remove::<MaterialBindingOverride>();
            }) {
                return false;
            }
        }
        if let Some(route) = route {
            self.expected.mesh.is_some()
                && self.set_standard(world, Some(&route.route))
                && self.apply_metadata(world, route)
        } else {
            self.qualified(world)
        }
    }

    fn apply_metadata(&mut self, world: &mut World, composed: &ComposedClipRoute) -> bool {
        let original = composed.original.as_ref().map(Handle::id);
        if self.expected.original != original {
            let expected = SurfaceBindingSnapshot {
                original,
                ..self.expected
            };
            if !self.change(world, expected, |target| {
                if let Some(original) = &composed.original {
                    target.insert(OriginalRenderMaterial(original.clone()));
                } else {
                    target.remove::<OriginalRenderMaterial>();
                }
            }) {
                return false;
            }
        }
        let selection_base = composed
            .selection_base
            .as_ref()
            .filter(|_| composed.selection_override);
        let selection_override = selection_base.is_some();
        let base_id = selection_base.map(Handle::id);
        if self.expected.selection_base != base_id
            || self.expected.selection_override != selection_override
        {
            let expected = SurfaceBindingSnapshot {
                selection_base: base_id,
                selection_override,
                ..self.expected
            };
            if !self.change(world, expected, |target| {
                if let Some(base) = selection_base {
                    target.insert((SelectionColorOverride, SelectionBaseMaterial(base.clone())));
                } else {
                    target.remove::<(SelectionColorOverride, SelectionBaseMaterial)>();
                }
            }) {
                return false;
            }
        }
        self.qualified(world)
    }
}

/// Strong handles preserve the old physical route until the attempt finishes.
/// Recovery reuses the same checked writes; it never edits shared assets.
struct BindingBackup {
    standard: Option<Handle<StandardMaterial>>,
    wrapper: Option<Handle<SectionClipMaterial>>,
    underlying: Option<Handle<StandardMaterial>>,
    original: Option<Handle<StandardMaterial>>,
    selection_base: Option<Handle<StandardMaterial>>,
    selection_override: bool,
    own: bool,
}

impl BindingBackup {
    fn capture(world: &World, entity: Entity) -> Option<Self> {
        let target = world.get_entity(entity).ok()?;
        let snapshot = SurfaceBindingSnapshot::capture(&target);
        Some(Self {
            standard: target
                .get::<MeshMaterial3d<StandardMaterial>>()
                .map(|material| material.0.clone()),
            wrapper: target
                .get::<MeshMaterial3d<SectionClipMaterial>>()
                .map(|material| material.0.clone()),
            underlying: target
                .get::<SectionClipUnderlyingMaterial>()
                .map(|material| material.0.clone()),
            original: target
                .get::<OriginalRenderMaterial>()
                .map(|material| material.0.clone()),
            selection_base: target
                .get::<SelectionBaseMaterial>()
                .map(|material| material.0.clone()),
            selection_override: snapshot.selection_override,
            own: snapshot.owns_wrapper,
        })
    }

    fn restore(self, world: &mut World, attempt: &mut BindingAttempt<'_>, same_stage: bool) {
        if !attempt.is_current(world) || attempt.expected.foreign {
            return;
        }
        set_committing(world, Some(attempt.entity));
        if same_stage
            && self.own
            && let (Some(wrapper), Some(underlying)) = (self.wrapper, self.underlying)
        {
            let composed = ComposedClipRoute {
                route: underlying,
                original: self.original,
                selection_base: self.selection_base,
                selection_override: self.selection_override,
            };
            attempt.bind(world, &wrapper, &composed);
        } else if attempt.release(world, None) {
            // A retired stage may not regain its old material or metadata.
            // Only the live authored handle is eligible after that boundary.
            let authored = world
                .get::<ProjectedSourceMaterial>(attempt.entity)
                .map(|source| source.0.clone());
            let standard = if same_stage {
                self.standard.or(authored)
            } else {
                authored
            };
            if attempt.expected.mesh.is_some() && attempt.set_standard(world, standard.as_ref()) {
                if let Some(route) = standard {
                    let composed = if same_stage {
                        ComposedClipRoute {
                            route,
                            original: self.original,
                            selection_base: self.selection_base,
                            selection_override: self.selection_override,
                        }
                    } else {
                        ComposedClipRoute::from_current(route)
                    };
                    attempt.apply_metadata(world, &composed);
                }
            }
        }
        set_committing(world, None);
    }
}

/// If an observer installed a competing standard route during a failed new
/// Bind, remove only the wrapper this attempt introduced. A newer wrapper,
/// foreign claim or source-only mutation is left to the existing owner/audit.
fn withdraw_rejected_wrapper(
    world: &mut World,
    entity: Entity,
    before: SurfaceBindingSnapshot,
    handle: &Handle<SectionClipMaterial>,
    composed: &ComposedClipRoute,
) {
    let Some(actual) = snapshot(world, entity) else {
        return;
    };
    if before.wrapper == Some(handle.id())
        || actual.wrapper != Some(handle.id())
        || actual.underlying != Some(composed.route.id())
        || !actual.owns_wrapper
        || actual.foreign
        || actual.standard.is_none()
        || actual.standard == before.standard
    {
        return;
    }
    let recovery_frame = SurfaceFrameSnapshot::capture(world);
    let mut attempt = BindingAttempt {
        entity,
        expected: actual,
        frame: &recovery_frame,
        action: None,
    };
    set_committing(world, Some(entity));
    attempt.release(world, None);
    set_committing(world, None);
}

fn snapshot(world: &World, entity: Entity) -> Option<SurfaceBindingSnapshot> {
    world
        .get_entity(entity)
        .ok()
        .map(|entity| SurfaceBindingSnapshot::capture(&entity))
}

fn set_committing(world: &mut World, entity: Option<Entity>) {
    world
        .resource_mut::<SectionClipProjectionState>()
        .committing_surface = entity;
}

fn retire_rejected(world: &mut World, key: Option<SurfaceVariantKey>) {
    if let Some(key) = key {
        world
            .resource_mut::<SectionClipProjectionState>()
            .retire_unowned_variant(key);
    }
    world.resource_mut::<SectionClipDiagnostics>().work.rejected += 1;
}

fn forget_dead(world: &mut World, entity: Entity) -> bool {
    let mut projection = world.resource_mut::<SectionClipProjectionState>();
    let changed = projection.forget_wrapped(entity);
    projection.pending.remove(entity);
    projection.selected_meshes.remove(&entity);
    projection.hovered_meshes.remove(&entity);
    projection.hover_ancestry.remove(&entity);
    projection.dependencies.clear_waiter(entity);
    drop(projection);
    clear_recovered_clip_diagnostics(&mut world.resource_mut::<SectionClipDiagnostics>(), entity);
    changed
}

fn reject_live(world: &mut World, entity: Entity, retry: bool) -> bool {
    let Some(actual) = snapshot(world, entity) else {
        return forget_dead(world, entity);
    };
    let mut projection = world.resource_mut::<SectionClipProjectionState>();
    let changed = if actual.matches_binding(&projection, entity) {
        false
    } else {
        projection.forget_wrapped(entity)
    };
    let missing_ordinary = actual.mesh.is_some()
        && actual.source.is_some()
        && actual.standard.is_none()
        && !actual.foreign;
    if retry
        && (projection.selected_meshes.contains(&entity)
            || actual.wrapper.is_some()
            || missing_ordinary)
    {
        projection.pending.extend([entity]);
    }
    changed
}
