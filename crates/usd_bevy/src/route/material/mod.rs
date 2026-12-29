//! Material route: a gprim's bound `UsdShade` Material → [`StandardMaterial`].
//!
//! Runs after the mesh route, replacing the placeholder material the mesh route
//! attaches. Reads the `material:binding` and decodes the bound
//! `UsdPreviewSurface` (and Omni/MaterialX equivalents) via [`crate::read::shade`].
//! Resolves textures from the filesystem or embedded `.usdz` archives into [`Assets<Image>`].

mod archive;
mod builder;
mod consumers;
mod material_cache;
mod provenance;
mod sampling;
mod texture_cache;
mod texture_compose;

pub use archive::archive_paths_for_stage;
pub use builder::MaterialRoute;
pub(in crate::route) use builder::apply_face_policy;
pub(crate) use consumers::MaterialConsumerIndex;
pub(crate) use material_cache::InitialMaterialMemo;
pub(in crate::route) use material_cache::intern_material_for_geometry;

/// The latest source projection, independent of temporary renderer bindings.
#[derive(bevy::prelude::Component, Debug, Clone)]
pub struct ProjectedSourceMaterial(pub bevy::prelude::Handle<bevy::pbr::StandardMaterial>);

/// Explicit claim on the standard material binding by another material route.
/// The claim is valid only while its concrete owning component is present.
/// This keeps source projection independent of application-specific materials.
#[derive(bevy::prelude::Component, Clone, Copy)]
pub struct MaterialBindingOverride {
    owner: std::any::TypeId,
    present: fn(&bevy::ecs::world::EntityRef<'_>) -> bool,
}

impl MaterialBindingOverride {
    pub fn for_component<T: bevy::prelude::Component>() -> Self {
        Self {
            owner: std::any::TypeId::of::<T>(),
            present: |entity| entity.get::<T>().is_some(),
        }
    }

    pub fn belongs_to<T: bevy::prelude::Component>(&self) -> bool {
        self.owner == std::any::TypeId::of::<T>()
    }

    /// Check the concrete owning component, not only the claim marker.
    pub fn is_active_on(&self, entity: &bevy::ecs::world::EntityRef<'_>) -> bool {
        (self.present)(entity)
    }

    fn is_active(world: &bevy::prelude::World, entity: bevy::prelude::Entity) -> bool {
        world.get_entity(entity).is_ok_and(|entity| {
            entity
                .get::<Self>()
                .is_some_and(|claim| claim.is_active_on(&entity))
        })
    }
}

/// Geometry may supply a placeholder only before source projection, and only
/// when neither a standard material nor an explicit extension owns binding.
pub(crate) fn needs_placeholder_material(
    world: &bevy::prelude::World,
    entity: bevy::prelude::Entity,
) -> bool {
    world.get::<ProjectedSourceMaterial>(entity).is_none()
        && !MaterialBindingOverride::is_active(world, entity)
        && world
            .get::<bevy::pbr::MeshMaterial3d<bevy::pbr::StandardMaterial>>(entity)
            .is_none()
}

pub(in crate::route) fn project_authored_material(
    world: &mut bevy::prelude::World,
    entity: bevy::prelude::Entity,
    handle: bevy::prelude::Handle<bevy::pbr::StandardMaterial>,
) -> bool {
    use bevy::pbr::{MeshMaterial3d, StandardMaterial};
    let source_changed = world
        .get::<ProjectedSourceMaterial>(entity)
        .is_none_or(|source| source.0 != handle);
    if source_changed {
        let Ok(mut target) = world.get_entity_mut(entity) else {
            return false;
        };
        target.insert(ProjectedSourceMaterial(handle));
    }
    // Inserting source authority can synchronously notify route owners.
    // Re-read the live claim and source after those notifications.
    let stale_claim = world.get::<MaterialBindingOverride>(entity).is_some()
        && !MaterialBindingOverride::is_active(world, entity);
    if stale_claim && let Ok(mut target) = world.get_entity_mut(entity) {
        target.remove::<MaterialBindingOverride>();
    }
    let extension_owned = MaterialBindingOverride::is_active(world, entity);
    let standard_present = world
        .get::<MeshMaterial3d<StandardMaterial>>(entity)
        .is_some();
    if extension_owned {
        if standard_present && let Ok(mut target) = world.get_entity_mut(entity) {
            target.remove::<MeshMaterial3d<StandardMaterial>>();
        }
        return source_changed || standard_present || stale_claim;
    }
    // Preserve temporary ordinary presentation when authority is unchanged,
    // but repair a missing binding using the latest actual source.
    if (source_changed || !standard_present)
        && let Some(latest) = world
            .get::<ProjectedSourceMaterial>(entity)
            .map(|source| source.0.clone())
        && let Ok(mut target) = world.get_entity_mut(entity)
    {
        target.insert(MeshMaterial3d(latest));
        if MaterialBindingOverride::is_active(world, entity)
            && let Ok(mut target) = world.get_entity_mut(entity)
        {
            target.remove::<MeshMaterial3d<StandardMaterial>>();
        }
        return true;
    }
    source_changed || stale_claim
}
pub use material_cache::{MaterialCacheStats, UsdMaterialCache};
pub use provenance::{MaterialProjectionProvenance, MaterialProjectionStatus};
pub use texture_cache::{TextureCacheKey, TextureCacheStats, UsdTextureCache};

pub(crate) fn cleanup_retired_materials(world: &mut bevy::ecs::world::World) {
    material_cache::cleanup_retired_materials(world);
}

/// Route-level counters kept separate from cache counters so profiling can
/// distinguish route dispatch from material/texture reuse.
#[derive(bevy::ecs::resource::Resource, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MaterialRouteDiagnostics {
    pub matches: u64,
    pub projects: u64,
    pub patches: u64,
    pub descriptor_reads: u64,
}

pub(crate) fn record_match(world: &mut bevy::ecs::world::World) {
    world.init_resource::<MaterialRouteDiagnostics>();
    world.resource_mut::<MaterialRouteDiagnostics>().matches += 1;
}

pub(crate) fn record_project(world: &mut bevy::ecs::world::World) {
    world.init_resource::<MaterialRouteDiagnostics>();
    world.resource_mut::<MaterialRouteDiagnostics>().projects += 1;
}

pub(crate) fn record_patch(world: &mut bevy::ecs::world::World) {
    world.init_resource::<MaterialRouteDiagnostics>();
    world.resource_mut::<MaterialRouteDiagnostics>().patches += 1;
}

pub(crate) fn record_descriptor_read(world: &mut bevy::ecs::world::World) {
    world.init_resource::<MaterialRouteDiagnostics>();
    world
        .resource_mut::<MaterialRouteDiagnostics>()
        .descriptor_reads += 1;
}

#[cfg(test)]
#[path = "../../../tests/unit/route/material/fallback_tests.rs"]
mod fallback_tests;
#[cfg(test)]
#[path = "../../../tests/unit/route/material/package_isolation_tests.rs"]
mod package_isolation_tests;
#[cfg(test)]
#[path = "../../../tests/unit/route/material/tests.rs"]
mod tests;
