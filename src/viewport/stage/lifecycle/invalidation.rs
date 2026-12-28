use bevy::prelude::{Resource, World};
use viewport_protocol::{ClassificationRecipe, HierarchySource, SelectionReadModel};

/// Presentation intent captured at the activation boundary and consumed only
/// after the matching semantic/BIM generation is observable.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub(crate) struct PendingActivationPresentation {
    pub(crate) generation: u64,
    pub(crate) desired_provider: HierarchySource,
    pub(crate) classification_recipe: Option<ClassificationRecipe>,
    pub(crate) selection: Option<SelectionReadModel>,
}

/// Clears all derived state that is scoped to the stage being replaced.
/// Source projection starts again from the newly activated LiveStage, while
/// the selected hierarchy provider remains a user presentation preference.
pub(super) fn reset_derived_state(world: &mut World, activation_generation: u64) {
    crate::viewport::navigation::camera::retire_stage_camera(world);
    let desired_provider = world
        .get_resource::<crate::viewport::rendering::scene::ActiveHierarchyProvider>()
        .map_or(HierarchySource::Prim, |provider| provider.source());
    let classification_recipe = world
        .get_resource::<crate::viewport::rendering::scene::BimClassificationRecipeState>()
        .and_then(|state| state.recipe().cloned())
        .or_else(|| {
            world
                .get_resource::<crate::viewport::rendering::scene::ActiveHierarchyProvider>()
                .and_then(|provider| provider.classification_recipe().cloned())
        });
    let selection = world
        .get_resource::<crate::viewport::rendering::scene::SelectedTargets>()
        .map(|selected| selected.0.clone())
        .filter(|selection| !selection.targets.is_empty());
    world.insert_resource(PendingActivationPresentation {
        generation: activation_generation,
        desired_provider,
        classification_recipe,
        selection,
    });

    if let Some(hooks) = world
        .get_resource::<crate::viewport::stage::ProductStageLifecycleHooks>()
        .copied()
    {
        (hooks.on_reset_derived)(world, activation_generation);
    }
    if let Some(mut classification) =
        world.get_resource_mut::<crate::viewport::rendering::scene::BimClassificationRecipeState>()
    {
        classification.set(None);
    }

    if let Some(mut provider) =
        world.get_resource_mut::<crate::viewport::rendering::scene::ActiveHierarchyProvider>()
    {
        provider.set(viewport_protocol::HierarchySource::Prim, None);
    }
    if let Some(mut index) =
        world.get_resource_mut::<crate::viewport::rendering::scene::SceneAnchorIndex>()
    {
        index.clear_logical_hierarchy();
    }
    if let Some(mut projection) =
        world.get_resource_mut::<crate::viewport::rendering::scene::CurrentHierarchyProjection>()
    {
        *projection = crate::viewport::rendering::scene::CurrentHierarchyProjection::empty(
            viewport_protocol::HierarchySource::Prim,
            0,
        );
    }
    if let Some(mut selected) =
        world.get_resource_mut::<crate::viewport::rendering::scene::SelectedTargets>()
    {
        let _ = selected.clear();
    }
    if let Some(mut selected_prim) =
        world.get_resource_mut::<crate::viewport::rendering::scene::SelectedPrim>()
    {
        selected_prim.0 = None;
    }
    if let Some(mut derivatives) =
        world.get_resource_mut::<crate::cache::render_derivative::RenderDerivativeIndex>()
    {
        derivatives.reset_for_stage_boundary();
    }
    if let Some(mut extent) =
        world.get_resource_mut::<crate::viewport::rendering::scene::SceneExtent>()
    {
        *extent = crate::viewport::rendering::scene::SceneExtent::default();
    }
    if let Some(mut framing_geometry) =
        world.get_resource_mut::<crate::viewport::rendering::scene::SceneFramingGeometry>()
    {
        *framing_geometry = crate::viewport::rendering::scene::SceneFramingGeometry::default();
    }
}

/// Resets only source/semantic state while a validated Scene-cache
/// presentation remains visible during canonical LiveStage installation.
/// Cache-owned hierarchy, selection intent, lookup, residency, and resident
/// mesh handles intentionally keep their lifetimes across this boundary.
pub(super) fn reset_source_derived_state(world: &mut World, activation_generation: u64) {
    crate::viewport::navigation::camera::retire_stage_camera(world);
    let desired_provider = world
        .get_resource::<crate::viewport::rendering::scene::ActiveHierarchyProvider>()
        .map_or(HierarchySource::Prim, |provider| provider.source());
    let classification_recipe = world
        .get_resource::<crate::viewport::rendering::scene::BimClassificationRecipeState>()
        .and_then(|state| state.recipe().cloned())
        .or_else(|| {
            world
                .get_resource::<crate::viewport::rendering::scene::ActiveHierarchyProvider>()
                .and_then(|provider| provider.classification_recipe().cloned())
        });
    let selection = world
        .get_resource::<crate::viewport::rendering::scene::SelectedTargets>()
        .map(|selected| selected.0.clone())
        .filter(|selection| !selection.targets.is_empty());
    world.insert_resource(PendingActivationPresentation {
        generation: activation_generation,
        desired_provider,
        classification_recipe,
        selection,
    });

    if let Some(hooks) = world
        .get_resource::<crate::viewport::stage::ProductStageLifecycleHooks>()
        .copied()
    {
        (hooks.on_reset_source_derived)(world, activation_generation);
    }
    if let Some(mut derivatives) =
        world.get_resource_mut::<crate::cache::render_derivative::RenderDerivativeIndex>()
    {
        derivatives.promote_pending_stage_entries();
    }
}

/// Reconciles retained presentation intent after the current generation has
/// produced both semantic/BIM state and a usable scene-anchor index. No timer
/// or blind retry is involved: the pending record remains until its source
/// generation is actually ready.
pub(crate) fn rehydrate_activation_presentation(world: &mut World) {
    let Some(pending) = world
        .get_resource::<PendingActivationPresentation>()
        .cloned()
    else {
        return;
    };
    let Some(stage_info) = world.get_resource::<crate::viewport::stage::StageInfo>() else {
        return;
    };
    if pending.generation != stage_info.activation_generation {
        return;
    }
    let semantic_ready = world
        .get_resource::<crate::viewport::stage::ProductStageLifecycleHooks>()
        .copied()
        .is_none_or(|hooks| (hooks.is_semantic_ready)(world));
    if !semantic_ready {
        return;
    }

    let resolved_selection = pending.selection.as_ref().map(|selection| {
        let index = world.resource::<crate::viewport::rendering::scene::SceneAnchorIndex>();
        let targets = selection
            .targets
            .iter()
            .filter(|target| {
                if index.has_logical_authority() {
                    index.retains_logical_selection(target)
                } else {
                    index.resolve(target).is_some()
                }
            })
            .cloned()
            .collect::<Vec<_>>();
        let primary = selection
            .primary
            .as_ref()
            .filter(|primary| targets.contains(primary))
            .cloned()
            .or_else(|| targets.first().cloned());
        SelectionReadModel { targets, primary }
    });
    if resolved_selection
        .as_ref()
        .is_some_and(|selection| !selection.targets.is_empty())
        || (pending.selection.is_some()
            && world
                .get_resource::<crate::viewport::rendering::scene::SceneAnchorIndex>()
                .is_some_and(|index| index.has_logical_authority()))
    {
        // The index has projected at least one retained target, so selection
        // can be restored without exposing a stale Bevy entity.
        let selection = resolved_selection
            .as_ref()
            .expect("resolved selection checked above");
        {
            let Some(mut selected) =
                world.get_resource_mut::<crate::viewport::rendering::scene::SelectedTargets>()
            else {
                return;
            };
            if selected.replace(selection.clone()).is_err() {
                return;
            }
        }
        let primary = selection.primary.as_ref().and_then(|target| {
            world
                .resource::<crate::viewport::rendering::scene::SceneAnchorIndex>()
                .resolve(target)
        });
        if let Some(mut selected_prim) =
            world.get_resource_mut::<crate::viewport::rendering::scene::SelectedPrim>()
        {
            selected_prim.0 = primary;
        }
        if let Some(mut pending_mut) = world.get_resource_mut::<PendingActivationPresentation>() {
            pending_mut.selection = None;
        }
    } else if pending.selection.is_some()
        && world
            .get_resource::<usd_bevy::ProgressiveProjectionState>()
            .is_some_and(|state| state.readiness() == usd_bevy::ProjectionReadiness::Ready)
        && world
            .get_resource::<crate::viewport::rendering::scene::SceneAnchorIndex>()
            .is_some_and(|index| index.revision() > 0)
    {
        // Only a complete projection proves that a retained target disappeared.
        // Clear the pending selection so it does not block classification rehydration.
        if let Some(pending_mut) = world.get_resource_mut::<PendingActivationPresentation>() {
            let mut pending_mut = pending_mut;
            pending_mut.selection = None;
        }
    } else if let Some(selection) = pending.selection.clone() {
        // Keep the logical selection visible while the entity-backed Scene
        // index catches up.  The provider and BIM projection do not require
        // a resolved Bevy entity, and the pending record remains authoritative
        // for the later entity resolution pass.
        let Some(mut selected) =
            world.get_resource_mut::<crate::viewport::rendering::scene::SelectedTargets>()
        else {
            return;
        };
        if selected.replace(selection).is_err() {
            return;
        }
    }

    if let Some(recipe) = pending.classification_recipe {
        if let Some(mut classification) =
            world.get_resource_mut::<crate::viewport::rendering::scene::BimClassificationRecipeState>()
        {
            classification.set(Some(recipe.clone()));
        }
        if pending.desired_provider == viewport_protocol::HierarchySource::BimClassification {
            if let Some(mut provider) = world
                .get_resource_mut::<crate::viewport::rendering::scene::ActiveHierarchyProvider>(
            ) {
                provider.set(
                    viewport_protocol::HierarchySource::BimClassification,
                    Some(recipe.clone()),
                );
            }
        }
    } else if pending.desired_provider == viewport_protocol::HierarchySource::BimClassification {
        if let Some(mut provider) =
            world.get_resource_mut::<crate::viewport::rendering::scene::ActiveHierarchyProvider>()
        {
            provider.set(viewport_protocol::HierarchySource::BimClassification, None);
        }
    }
    if world
        .get_resource::<PendingActivationPresentation>()
        .is_some_and(|pending| pending.selection.is_none())
    {
        world.remove_resource::<PendingActivationPresentation>();
    }
}
