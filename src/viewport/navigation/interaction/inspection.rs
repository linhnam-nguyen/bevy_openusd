//! Native host inspection admission through the existing interaction owner.

use bevy::ecs::system::SystemState;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::{Assets, Mesh3d, Res, ResMut, World};
use usd_bevy::route::material::{MaterialBindingOverride, ProjectedSourceMaterial};
use viewport_protocol::SessionId;
use viewport_protocol::viewport::interaction::InteractionStamp;

use super::{InteractionState, InteractionView, action_context};
use crate::viewport::navigation::camera::CameraMount;
use crate::viewport::navigation::input::ViewerInteractionGate;
use crate::viewport::navigation::section_box::{
    SectionBoxState, SectionClipMaterial, SectionClipUnderlyingMaterial,
    clipping::{InspectionTransparency, inspection_material_supported},
};
use crate::viewport::navigation::selection::{
    SelectedRenderableProjection, SelectedTargets, SelectionBaseMaterial,
};
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::rendering::scene::visualization::{DisplayToggles, OriginalRenderMaterial};
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::stage::{CandidateReadModel, Spawned, StageInfo};

pub(crate) struct InspectionInvocation<'a> {
    pub(crate) session: &'a SessionId,
    pub(crate) token: u64,
    pub(crate) stamp: InteractionStamp,
    pub(crate) opacity: Option<f32>,
}

/// The native host retains its controller execution fence for this synchronous
/// call. Recompute the same live stamp used by ordinary interaction commands.
pub(crate) fn apply_native_inspection(
    world: &mut World,
    request: InspectionInvocation<'_>,
    _permit: &viewport_streaming::application::ControllerExecutionPermit<'_>,
) -> Result<(), &'static str> {
    if world.contains_resource::<CandidateReadModel>() {
        return Err("Stage activation is pending");
    }
    let eligible = if request.opacity.is_some() {
        world
            .get_resource::<SelectedRenderableProjection>()
            .zip(world.get_resource::<Assets<StandardMaterial>>())
            .zip(world.get_resource::<SelectedTargets>())
            .zip(world.get_resource::<SceneAnchorIndex>())
            .is_some_and(|(((selected, materials), selection), scene)| {
                selected.outline_memberships_ready(
                    selection.revision(),
                    (scene.revision(), scene.resident_binding_revision()),
                ) && selected.renderables().iter().any(|entity| {
                    let Ok(renderable) = world.get_entity(*entity) else {
                        return false;
                    };
                    if !renderable.contains::<Mesh3d>() {
                        return false;
                    }
                    if renderable
                        .get::<MaterialBindingOverride>()
                        .is_some_and(|claim| {
                            !claim.belongs_to::<MeshMaterial3d<SectionClipMaterial>>()
                                && claim.is_active_on(&renderable)
                        })
                    {
                        return false;
                    }
                    let standard = renderable.get::<MeshMaterial3d<StandardMaterial>>();
                    let wrapped = renderable.get::<MeshMaterial3d<SectionClipMaterial>>();
                    let source = renderable.get::<ProjectedSourceMaterial>();
                    let original = renderable.get::<OriginalRenderMaterial>();
                    let base = renderable.get::<SelectionBaseMaterial>();
                    let underlying = renderable.get::<SectionClipUnderlyingMaterial>();
                    if standard.is_none() && wrapped.is_none() {
                        return false;
                    }
                    let authored = source
                        .map(|source| &source.0)
                        .or_else(|| original.map(|original| &original.0))
                        .or_else(|| base.map(|base| &base.0))
                        .or_else(|| standard.map(|standard| &standard.0))
                        .or_else(|| underlying.map(|underlying| &underlying.0));
                    authored
                        .and_then(|handle| materials.get(handle))
                        .is_some_and(inspection_material_supported)
                })
            })
    } else {
        true
    };
    let mut system = SystemState::<(
        InteractionView,
        Option<ResMut<InteractionState>>,
        Option<ResMut<InspectionTransparency>>,
        Option<Res<StageInfo>>,
        Option<Res<Spawned>>,
        Option<Res<SceneAnchorIndex>>,
        Option<Res<CurrentHierarchyProjection>>,
        Option<Res<SelectedTargets>>,
        Option<Res<SectionBoxState>>,
        Option<Res<ViewerSettingsState>>,
        Option<Res<CameraMount>>,
        ViewerInteractionGate,
        Option<Res<DisplayToggles>>,
    )>::new(world);
    let (
        view,
        state,
        inspection,
        stage,
        spawned,
        scene,
        hierarchy,
        selection,
        section,
        settings,
        mount,
        gate,
        toggles,
    ) = system
        .get_mut(world)
        .expect("inspection system parameters should be available");
    let (
        Some(mut state),
        Some(mut inspection),
        Some(stage),
        Some(scene),
        Some(selection),
        Some(toggles),
    ) = (state, inspection, stage, scene, selection, toggles)
    else {
        return Err("Inspection is unavailable before renderer initialization");
    };
    if request.opacity.is_some() && !eligible {
        return Err("Inspection requires a coherent selection with a supported resident material");
    }
    let (stamp, ready) = view.stamp(
        stage.activation_generation,
        scene.revision(),
        hierarchy
            .as_ref()
            .map_or(0, |projection| projection.revision()),
        selection.revision(),
        section.as_deref(),
    );
    let actions = action_context(
        ready && !gate.locked() && spawned.as_ref().is_some_and(|spawned| spawned.0),
        view.controller.is_current(Some(request.session)),
        mount.as_deref(),
        &selection.0,
        settings.as_deref(),
        section.as_deref(),
        state.active(),
        state.dragging(),
    );
    state.invoke_inspection(
        request,
        stamp,
        actions,
        toggles.renderer.render_mode,
        &mut inspection,
    )
}
