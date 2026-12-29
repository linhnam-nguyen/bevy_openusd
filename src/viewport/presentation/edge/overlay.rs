//! Edge overlay component, material lifecycle, mode resolution, and per-entity
//! overlay application helpers.

use bevy::ecs::hierarchy::ChildOf;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::{RenderMode, RendererConfiguration, SceneAnchor};

use super::cache::EdgeOverlayMode;
use super::feature_edges::EdgePinTier;
use super::grouped_outline::GroupedEdgeOutline;
use super::ranking::{is_descendant_of, is_prim_path_match};
use crate::viewport::navigation::selection::{
    HoverColorMaterial, SelectedRenderableProjection, SelectionBaseMaterial,
};

const BASE_EDGE_OVERLAY_ALPHA: f32 = 0.9;

/// Shared edge presentation materials separating fadeable ordinary overlays
/// from crisp full-alpha pinned (selected/hovered) overlays.
#[derive(Resource, Debug, Clone)]
pub(in crate::viewport::presentation) struct EdgeOverlayMaterial {
    pub(super) ordinary: Handle<StandardMaterial>,
    pub(super) pinned: Handle<StandardMaterial>,
}

impl EdgeOverlayMaterial {
    fn create_standard_material() -> StandardMaterial {
        StandardMaterial {
            base_color: Color::srgba(0.12, 0.80, 1.0, BASE_EDGE_OVERLAY_ALPHA),
            unlit: true,
            alpha_mode: AlphaMode::Blend,
            cull_mode: None,
            // Metal rejects depth bias for the generated LineList topology.
            depth_bias: 0.0,
            ..default()
        }
    }

    fn new(materials: &mut Assets<StandardMaterial>) -> Self {
        Self {
            ordinary: materials.add(Self::create_standard_material()),
            pinned: materials.add(Self::create_standard_material()),
        }
    }
}

/// Marks a child or managed entity as part of the cached edge presentation pass.
#[derive(Component, Debug)]
pub(crate) struct EdgeOverlay {
    source_mesh: AssetId<Mesh>,
}

impl EdgeOverlay {
    pub(super) const fn new(source_mesh: AssetId<Mesh>) -> Self {
        Self { source_mesh }
    }

    pub(super) fn set_source_mesh(&mut self, source_mesh: AssetId<Mesh>) {
        self.source_mesh = source_mesh;
    }
}

pub(in crate::viewport::presentation) fn init_edge_overlay_material(
    mut commands: Commands,
    mut materials: ResMut<Assets<StandardMaterial>>,
    existing: Option<Res<EdgeOverlayMaterial>>,
) {
    if existing.is_some() {
        return;
    }

    commands.insert_resource(EdgeOverlayMaterial::new(&mut materials));
}

pub(super) type PerEntityOverlayQueryItem<'a> = (
    Entity,
    &'a mut EdgeOverlay,
    &'a mut Mesh3d,
    &'a mut MeshMaterial3d<StandardMaterial>,
    &'a mut Visibility,
    Option<&'a ChildOf>,
);

pub(super) type PerEntityOverlayFilter = (
    Without<UsdPrimRef>,
    Without<UsdPrototypePart>,
    Without<UsdMeshSubsetPart>,
    Without<GroupedEdgeOutline>,
);

pub(super) type GroupedOutlineQueryItem<'a> = (
    Entity,
    &'a mut EdgeOverlay,
    &'a mut Mesh3d,
    &'a mut MeshMaterial3d<StandardMaterial>,
    &'a mut Visibility,
);

pub(super) type GroupedOutlineFilter = (
    With<GroupedEdgeOutline>,
    Without<UsdPrimRef>,
    Without<UsdPrototypePart>,
    Without<UsdMeshSubsetPart>,
);

/// Resolves the active edge overlay pass mode from clipping and renderer state.
///
/// Feature edges are suppressed in [`RenderMode::Wireframe`] so they do not
/// collide with Bevy's global wireframe, while explicit wireframe edge overlays
/// (`renderer.edges`) remain independent.
#[must_use]
pub(super) fn resolve_edge_overlay_mode(
    clip_active: bool,
    renderer: &RendererConfiguration,
) -> EdgeOverlayMode {
    if clip_active {
        EdgeOverlayMode::Disabled
    } else if renderer.edges {
        EdgeOverlayMode::Wireframe
    } else if renderer.feature_edges && renderer.render_mode != RenderMode::Wireframe {
        EdgeOverlayMode::Feature {
            crease_angle_deg: renderer.feature_edge_crease_angle_deg,
        }
    } else {
        EdgeOverlayMode::Disabled
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_pin_tier(
    entity: Entity,
    prim_ref: Option<&UsdPrimRef>,
    selection_base: Option<&SelectionBaseMaterial>,
    entity_material: Option<&MeshMaterial3d<StandardMaterial>>,
    hover_root: Option<Entity>,
    hovered_anchor: Option<&SceneAnchor>,
    hover_color_material: Option<&HoverColorMaterial>,
    selected_projection: Option<&SelectedRenderableProjection>,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> EdgePinTier {
    let hovered_by_path = hovered_anchor.is_some_and(|anchor| {
        prim_ref.is_some_and(|prim| is_prim_path_match(&prim.path, &anchor.prim_path))
    });
    let hovered_by_root = hover_root.is_some_and(|root| is_descendant_of(entity, root, parents));
    let hovered_by_material = hover_color_material
        .is_some_and(|hover_mat| entity_material.is_some_and(|mat| mat.0 == hover_mat.0));
    let in_selected_projection =
        selected_projection.is_some_and(|proj| proj.renderables().contains(&entity));
    let hovered_by_color_override = selection_base.is_some()
        && hovered_anchor.is_some()
        && selected_projection.is_some_and(|proj| proj.generation() > 0 && !in_selected_projection);

    if hovered_by_path || hovered_by_root || hovered_by_material || hovered_by_color_override {
        EdgePinTier::Hovered
    } else if in_selected_projection || selection_base.is_some() {
        EdgePinTier::Selected
    } else {
        EdgePinTier::Ordinary
    }
}

pub(super) fn update_edge_material_alpha(
    materials: &mut Assets<StandardMaterial>,
    handle: &Handle<StandardMaterial>,
    fade_alpha: f32,
) {
    let Some(mut material) = materials.get_mut(handle) else {
        return;
    };
    let desired_alpha = (BASE_EDGE_OVERLAY_ALPHA * fade_alpha).clamp(0.1, 1.0);
    let current = material.base_color.to_srgba();
    if (current.alpha - desired_alpha).abs() > 1.0e-3 {
        material.base_color = Color::srgba(current.red, current.green, current.blue, desired_alpha);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_one_edge_overlay(
    commands: &mut Commands,
    source: Entity,
    source_mesh_id: AssetId<Mesh>,
    children: Option<&Children>,
    edge_handle: Option<Handle<Mesh>>,
    mesh_assets: &Assets<Mesh>,
    material: &Handle<StandardMaterial>,
    overlays: &mut Query<PerEntityOverlayQueryItem<'static>, PerEntityOverlayFilter>,
) {
    let existing_child =
        children.and_then(|children| children.iter().find(|child| overlays.get(*child).is_ok()));

    if mesh_assets.get(source_mesh_id).is_none() {
        if let Some(child) = existing_child
            && let Ok((_, _, _, _, mut visibility, _)) = overlays.get_mut(child)
        {
            set_edge_visibility(&mut visibility, Visibility::Hidden);
        }
        return;
    }

    if let Some(child) = existing_child {
        let Ok((_, mut overlay, mut edge_mesh, mut edge_material, mut visibility, _)) =
            overlays.get_mut(child)
        else {
            return;
        };

        if overlay.source_mesh != source_mesh_id {
            overlay.source_mesh = source_mesh_id;
        }
        if edge_material.0 != *material {
            edge_material.0 = material.clone();
        }
        if let Some(edge_handle) = edge_handle {
            if edge_mesh.0 != edge_handle {
                edge_mesh.0 = edge_handle;
            }
            set_edge_visibility(&mut visibility, Visibility::Inherited);
        } else {
            set_edge_visibility(&mut visibility, Visibility::Hidden);
        }
        return;
    }

    let Some(edge_handle) = edge_handle else {
        return;
    };

    commands.entity(source).with_children(|parent| {
        parent.spawn((
            EdgeOverlay::new(source_mesh_id),
            Mesh3d(edge_handle),
            MeshMaterial3d(material.clone()),
            bevy::pbr::wireframe::NoWireframe,
            Visibility::Inherited,
        ));
    });
}

pub(super) fn set_edge_visibility(visibility: &mut Visibility, desired: Visibility) {
    if *visibility != desired {
        *visibility = desired;
    }
}
