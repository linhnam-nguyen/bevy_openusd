//! Track callback-phase material writes and qualify the existing surface routes.
//!
//! Bevy publishes Assets' queued per-ID events in a scheduled PostUpdate system,
//! not at the point of mutation. Within our exclusive transaction a resource
//! change tick is a conservative write boundary, not a per-asset revision.

use std::collections::HashMap;
use std::fmt;

use bevy::asset::Assets;
use bevy::ecs::change_detection::{DetectChanges, Tick};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::{Entity, World};
use usd_bevy::route::material::ProjectedSourceMaterial;
use viewport_protocol::RenderMode;

use super::super::super::selection::{
    SelectionBaseMaterial, SelectionColorOverride, SelectionColorOverrideState,
};
use super::transition::{ReleaseMaterialPlan, SurfaceBindingSnapshot};
use super::{SectionClipMaterial, SectionClipProjectionState, SurfaceVariantKey};
use crate::viewport::presentation::material::{matches_ordinary_variant, same_material_content};
use crate::viewport::rendering::scene::visualization::{
    DisplayToggles, OriginalRenderMaterial, UniformRenderMaterial,
};

#[derive(Clone, Copy, Default)]
pub(super) struct MaterialWrites {
    pub(super) standard: bool,
    pub(super) clipped: bool,
}

impl MaterialWrites {
    pub(super) fn any(self) -> bool {
        self.standard || self.clipped
    }
}

struct ReleasedRoute {
    binding: SurfaceBindingSnapshot,
    plan: ReleaseMaterialPlan,
}

/// Ephemeral data in the existing clipping projection, never an asset owner.
/// Store ticks are observed before and after the known, callback-free material
/// writes. Acknowledging an owned write never clears a previously observed
/// unexpected write, nor acknowledges the other material store.
pub(super) struct MaterialWriteBoundary {
    standard: Option<Tick>,
    clipped: Option<Tick>,
    writes: MaterialWrites,
    releases: HashMap<Entity, ReleasedRoute>,
}

impl fmt::Debug for MaterialWriteBoundary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MaterialWriteBoundary")
            .field("standard", &self.standard)
            .field("clipped", &self.clipped)
            .field("standard_written", &self.writes.standard)
            .field("clipped_written", &self.writes.clipped)
            .field("release_count", &self.releases.len())
            .finish()
    }
}

fn standard_tick(world: &World) -> Option<Tick> {
    world
        .get_resource_ref::<Assets<StandardMaterial>>()
        .map(|assets| assets.last_changed())
}

fn clipped_tick(world: &World) -> Option<Tick> {
    world
        .get_resource_ref::<Assets<SectionClipMaterial>>()
        .map(|assets| assets.last_changed())
}

impl MaterialWriteBoundary {
    pub(super) fn capture(world: &World) -> Self {
        Self {
            standard: standard_tick(world),
            clipped: clipped_tick(world),
            writes: MaterialWrites::default(),
            releases: HashMap::new(),
        }
    }

    fn observe(&mut self, world: &World) {
        self.observe_ticks(standard_tick(world), clipped_tick(world));
    }

    fn observe_ticks(&mut self, standard: Option<Tick>, clipped: Option<Tick>) {
        self.writes.standard |= self.standard != standard;
        self.writes.clipped |= self.clipped != clipped;
        self.standard = standard;
        self.clipped = clipped;
    }

    pub(super) fn has_release(&self, entity: Entity) -> bool {
        self.releases.contains_key(&entity)
    }

    pub(super) fn record_release(
        &mut self,
        entity: Entity,
        binding: SurfaceBindingSnapshot,
        plan: ReleaseMaterialPlan,
    ) {
        self.releases
            .insert(entity, ReleasedRoute { binding, plan });
    }
}

impl SectionClipProjectionState {
    /// Call inside resource_scope, BEFORE the known direct asset operation;
    /// callbacks from removing the projection resource have already occurred.
    pub(super) fn observe_material_boundary(&mut self, world: &mut World) {
        if let Some(boundary) = self.material_boundary.as_mut() {
            boundary.observe(world);
            world.increment_change_tick();
        }
    }

    /// Only prepare_isolated calls this: it can add a new unbound asset, but
    /// cannot edit an existing material dependency or run ECS observers.
    pub(super) fn acknowledge_ordinary_allocation(&mut self, world: &mut World) {
        if let Some(boundary) = self.material_boundary.as_mut() {
            boundary.standard = standard_tick(world);
            world.increment_change_tick();
        }
    }

    /// Only the direct owner publication and plane writes call this. A
    /// callback after the scope reinserts the resource gets a fresh tick.
    pub(super) fn acknowledge_clip_publication(&mut self, world: &mut World) {
        if let Some(boundary) = self.material_boundary.as_mut() {
            boundary.clipped = clipped_tick(world);
            world.increment_change_tick();
        }
    }
}

/// Observe ALL writes since the preceding boundary, including those from
/// deferred apply, binding observers, restoration and scope reinsertion.
pub(super) fn take_writes(world: &mut World) -> MaterialWrites {
    if world
        .resource::<SectionClipProjectionState>()
        .material_boundary
        .is_none()
    {
        return MaterialWrites::default();
    }
    world.flush();
    let (standard, clipped) = (standard_tick(world), clipped_tick(world));
    let writes = {
        let mut projection = world.resource_mut::<SectionClipProjectionState>();
        let Some(boundary) = projection.material_boundary.as_mut() else {
            return MaterialWrites::default();
        };
        boundary.observe_ticks(standard, clipped);
        std::mem::take(&mut boundary.writes)
    };
    // Two callback phases in the same exclusive system must not share the
    // same mutation tick, even when no regular Bevy system intervenes.
    world.increment_change_tick();
    writes
}

/// Qualify the retained authored material snapshot and effective camera
/// policy published with this shared variant. The retained snapshot is reused,
/// not copied into a second store. Plane writes are independently qualified.
pub(super) fn accepted_variant_current(
    projection: &SectionClipProjectionState,
    key: SurfaceVariantKey,
    materials: &Assets<StandardMaterial>,
    clip: &SectionClipMaterial,
) -> bool {
    let Some(retained) = projection.retained_sources.get(&key) else {
        return false;
    };
    let Some((route_color, surface)) = projection.dependencies.accepted_policy(key) else {
        return false;
    };
    let source_current = match (key.recovery, materials.get(key.authored)) {
        (None, Some(source)) => same_material_content(source, &retained.material),
        (Some(serial), None) => serial == retained.serial,
        _ => false,
    };
    if !source_current
        || (key.route != key.authored
            && materials.get(key.route).map(|material| material.base_color) != route_color)
        || clip.extension.surface != surface
    {
        return false;
    }
    let base_current = if key.inspection {
        let mut expected = retained.material.as_ref().clone();
        expected.double_sided = true;
        same_material_content(&clip.base, &expected)
    } else {
        same_material_content(&clip.base, &retained.material)
    };
    base_current
        && (clip.extension.clip.enabled != 0) == key.clipped
        && (clip.extension.clip.crop_enabled != 0) == key.cropped
        && (!key.clipped
            || projection.section_world_to_box == Some(clip.extension.clip.world_to_box))
        && (!key.cropped || projection.crop_world_to_box == Some(clip.extension.clip.world_to_crop))
}

/// Ordinary releases retain their exact successful plan until the fence
/// closes. Existing ordinary tint/uniform bindings use the same material
/// builder as their original owner; never infer authority from a handle alone.
pub(super) fn ordinary_route_current(world: &World, entity: Entity) -> bool {
    let Ok(target) = world.get_entity(entity) else {
        return true;
    };
    let Some(materials) = world.get_resource::<Assets<StandardMaterial>>() else {
        return false;
    };
    let projection = world.resource::<SectionClipProjectionState>();
    if let Some(released) = projection
        .material_boundary
        .as_ref()
        .and_then(|b| b.releases.get(&entity))
    {
        return SurfaceBindingSnapshot::capture(&target) == released.binding
            && released.plan.is_current(materials)
            && target
                .get::<MeshMaterial3d<StandardMaterial>>()
                .is_some_and(|binding| materials.contains(&binding.0));
    }
    let Some(binding) = target.get::<MeshMaterial3d<StandardMaterial>>() else {
        // An ordinary foreign/legacy route is not owned by this clipping
        // transaction. The geometry owner separately rejects it when clipping
        // is actually required.
        return true;
    };
    if !materials.contains(&binding.0) {
        return false;
    }
    let Some(source) = target.get::<ProjectedSourceMaterial>() else {
        return true;
    };
    if !materials.contains(&source.0) {
        return false;
    }
    let mode = world
        .get_resource::<DisplayToggles>()
        .map(|toggles| toggles.renderer.render_mode);
    let matches_uniform = |handle: &bevy::asset::Handle<StandardMaterial>| {
        world
            .get_resource::<UniformRenderMaterial>()
            .is_some_and(|template| {
                matches_ordinary_variant(materials, &source.0, &template.0, handle)
            })
    };
    if target.contains::<SelectionColorOverride>() {
        let Some(template) = world
            .get_resource::<SelectionColorOverrideState>()
            .and_then(|state| state.accepted_tint_template(entity, world))
        else {
            // A managed binding without an applied owner is not a proof.
            // A successful same-frame release was already qualified above.
            return false;
        };
        let Some(base) = target.get::<SelectionBaseMaterial>() else {
            return false;
        };
        // The base render-mode owner runs before selection and clipping.
        // Authored and uniform are different policies, even if both assets live.
        let base_current = match mode {
            Some(RenderMode::UniformColor) => matches_uniform(&base.0),
            Some(_) => base.0 == source.0,
            None => false,
        };
        return base_current
            && matches_ordinary_variant(materials, &source.0, template, &binding.0);
    }
    if let Some(original) = target.get::<OriginalRenderMaterial>() {
        return mode == Some(RenderMode::UniformColor)
            && original.0 == source.0
            && matches_uniform(&binding.0);
    }
    // Direct or independently owned ordinary route (for example product
    // classification color). Its actual asset is live, not a cached wrapper.
    true
}
