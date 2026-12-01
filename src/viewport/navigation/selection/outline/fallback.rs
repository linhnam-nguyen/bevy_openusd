//! Selects the configured highlighting color for groups without a complete mask.

use std::collections::{HashMap, HashSet};

use bevy::camera::{MainPassResolutionOverride, NormalizedRenderTarget, RenderTarget};
use bevy::ecs::system::SystemParam;
use bevy::pbr::Material;
use bevy::prelude::*;
use bevy::window::PrimaryWindow;
use usd_bevy::ExtendedSkinMaterial;
use usd_bevy::route::gpu_instancing::{UsdInstancedDraw, UsdInstancedSelectionColor};
use viewport_protocol::{RenderMode, SceneAnchor};

use super::coverage::{CoverageKey, CoverageState, CoverageView, SelectionOutlineCoverage};
use super::skin_color::SkinSelectionOverride;
use super::{
    SelectedRenderableProjection, SelectedTargets, SelectionPresentationPolicy, color_from_rgb8,
};
use crate::viewport::navigation::section_box::{
    SectionClipMaterial, SectionClipUnderlyingMaterial,
};
use crate::viewport::navigation::selection::SelectionBaseMaterial;
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::visualization::DisplayToggles;

#[derive(Resource, Debug, Default)]
pub(crate) struct SelectionBoundaryFallback {
    groups: HashSet<SceneAnchor>,
    revision: u64,
    pub(super) coverage: CoverageState,
}

impl SelectionBoundaryFallback {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn contains_mesh(
        &self,
        projection: &SelectedRenderableProjection,
        entity: Entity,
    ) -> bool {
        !self.groups.is_empty()
            && projection
                .outline_groups(entity)
                .any(|anchor| self.groups.contains(anchor))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaterialSupport {
    Ready,
    Pending,
    Unsupported,
}

#[derive(Default)]
pub(crate) struct MaterialEligibility {
    generation: Option<u64>,
    unavailable: HashMap<Entity, MaterialSupport>,
}

#[derive(SystemParam)]
pub(crate) struct Materials<'w, 's> {
    standard: Option<Res<'w, Assets<StandardMaterial>>>,
    clipped: Option<Res<'w, Assets<SectionClipMaterial>>>,
    skin: Option<Res<'w, Assets<ExtendedSkinMaterial>>>,
    meshes: Query<
        'w,
        's,
        (
            Option<&'static SelectionBaseMaterial>,
            Option<&'static SectionClipUnderlyingMaterial>,
            Option<&'static MeshMaterial3d<StandardMaterial>>,
            Option<&'static MeshMaterial3d<SectionClipMaterial>>,
            Option<&'static MeshMaterial3d<ExtendedSkinMaterial>>,
            Option<&'static SkinSelectionOverride>,
        ),
        With<Mesh3d>,
    >,
    removed_standard: RemovedComponents<'w, 's, MeshMaterial3d<StandardMaterial>>,
    removed_clipped: RemovedComponents<'w, 's, MeshMaterial3d<SectionClipMaterial>>,
    removed_skin: RemovedComponents<'w, 's, MeshMaterial3d<ExtendedSkinMaterial>>,
    changed_meshes: Query<
        'w,
        's,
        Entity,
        (
            With<Mesh3d>,
            Or<(
                Changed<SelectionBaseMaterial>,
                Changed<SectionClipUnderlyingMaterial>,
                Changed<MeshMaterial3d<StandardMaterial>>,
                Changed<MeshMaterial3d<SectionClipMaterial>>,
                Changed<MeshMaterial3d<ExtendedSkinMaterial>>,
                Changed<SkinSelectionOverride>,
            )>,
        ),
    >,
}

impl Materials<'_, '_> {
    fn changed(&mut self) -> bool {
        let removed = (self.removed_standard.read().count() != 0)
            | (self.removed_clipped.read().count() != 0)
            | (self.removed_skin.read().count() != 0);
        removed
            || self
                .standard
                .as_ref()
                .is_some_and(|assets| assets.is_changed())
            || self
                .clipped
                .as_ref()
                .is_some_and(|assets| assets.is_changed())
            || self.skin.as_ref().is_some_and(|assets| assets.is_changed())
            || self.changed_meshes.iter().next().is_some()
    }

    fn support(&self, entity: Entity) -> MaterialSupport {
        let Ok((selection_base, clip_base, standard, clip, skin, skin_override)) =
            self.meshes.get(entity)
        else {
            return MaterialSupport::Pending;
        };
        let standard_handle = selection_base
            .map(|material| &material.0)
            .or_else(|| clip_base.map(|material| &material.0))
            .or_else(|| standard.map(|material| &material.0));
        let material = if let Some(handle) = standard_handle {
            self.standard.as_ref().and_then(|assets| assets.get(handle))
        } else if let Some(clip) = clip {
            self.clipped
                .as_ref()
                .and_then(|assets| assets.get(&clip.0))
                .map(|material| &material.base)
        } else if let Some(skin) = skin {
            let handle = skin_override
                .filter(|owner| owner.tint == skin.0)
                .map_or(&skin.0, |owner| &owner.base);
            self.skin
                .as_ref()
                .and_then(|assets| assets.get(handle))
                .map(|material| &material.base)
        } else {
            return MaterialSupport::Unsupported;
        };
        match material {
            None => MaterialSupport::Pending,
            Some(material)
                if !writes_scene_depth(material.alpha_mode)
                    || material.reads_view_transmission_texture() =>
            {
                MaterialSupport::Unsupported
            }
            Some(_) => MaterialSupport::Ready,
        }
    }
}

pub(super) fn writes_scene_depth(alpha: AlphaMode) -> bool {
    matches!(
        alpha,
        AlphaMode::Opaque | AlphaMode::Mask(_) | AlphaMode::AlphaToCoverage
    )
}

pub(crate) fn sync_selection_boundary_fallback(
    selection: Res<SelectedTargets>,
    scene_index: Res<SceneAnchorIndex>,
    projection: Res<SelectedRenderableProjection>,
    settings: Res<ViewerSettingsState>,
    policy: Option<Res<SelectionPresentationPolicy>>,
    toggles: Option<Res<DisplayToggles>>,
    mut fallback: ResMut<SelectionBoundaryFallback>,
    mut eligibility: Local<MaterialEligibility>,
    mut materials: Materials,
    parents: Query<&ChildOf>,
    chunks: Query<(Entity, &ChildOf, Option<&UsdInstancedSelectionColor>), With<UsdInstancedDraw>>,
    cameras: Query<
        (
            Entity,
            &Camera,
            &RenderTarget,
            Option<&Msaa>,
            Option<&MainPassResolutionOverride>,
        ),
        With<Camera3d>,
    >,
    primary_window: Query<Entity, With<PrimaryWindow>>,
    mailbox: Option<Res<SelectionOutlineCoverage>>,
    mut commands: Commands,
) {
    let style = settings.selection();
    let requested = style.boundary_enabled && !selection.0.targets.is_empty();
    let primary_window = primary_window.single().ok();
    let mut views = cameras
        .iter()
        .filter(|(_, camera, _, _, _)| camera.is_active)
        .map(|(entity, camera, target, msaa, resolution)| {
            CoverageView::from_camera(
                entity,
                camera,
                target.normalize(primary_window),
                msaa,
                resolution,
            )
        })
        .collect::<Vec<_>>();
    views.sort_unstable_by_key(|view| view.entity);
    let all_unavailable = requested
        && (views.is_empty()
            || policy.is_some_and(|policy| policy.uses_coarse(projection.renderables().len()))
            || toggles
                .is_some_and(|toggles| toggles.renderer.render_mode == RenderMode::RayTraced)
            || views.iter().any(|view| {
                matches!(
                    view.target,
                    None | Some(NormalizedRenderTarget::None { .. })
                ) || !matches!(view.samples, 1 | 4)
                    || view.size.is_none_or(|size| size.x == 0 || size.y == 0)
            }));
    let mut groups = HashSet::new();
    if all_unavailable {
        eligibility.generation = None;
        eligibility.unavailable.clear();
        groups.extend(selection.0.targets.iter().cloned());
    } else if requested {
        refresh_material_eligibility(&mut eligibility, &mut materials, &projection);
        for &entity in eligibility.unavailable.keys() {
            groups.extend(projection.outline_groups(entity).cloned());
        }
    } else {
        eligibility.generation = None;
        eligibility.unavailable.clear();
    }

    if !chunks.is_empty() {
        let mut roots = HashMap::<Entity, Vec<&SceneAnchor>>::new();
        if requested || style.color_change_enabled {
            for anchor in &selection.0.targets {
                if let Some(root) = scene_index.resolve(anchor) {
                    roots.entry(root).or_default().push(anchor);
                }
            }
        }
        let color = UsdInstancedSelectionColor(color_from_rgb8(style.selection_color).into());
        let mut matches_by_parent = HashMap::new();
        for (entity, parent, previous) in &chunks {
            let matched = *matches_by_parent.entry(parent.parent()).or_insert_with(|| {
                if roots.is_empty() {
                    return false;
                }
                let mut ancestor = Some(parent.parent());
                let mut matched = false;
                while let Some(entity) = ancestor {
                    if let Some(anchors) = roots.get(&entity) {
                        matched = true;
                        if requested {
                            groups.extend(anchors.iter().map(|anchor| (*anchor).clone()));
                        }
                    }
                    ancestor = parents.get(entity).ok().map(ChildOf::parent);
                }
                matched
            });
            if matched && previous != Some(&color) {
                commands.entity(entity).insert(color);
            } else if !matched && previous.is_some() {
                commands
                    .entity(entity)
                    .remove::<UsdInstancedSelectionColor>();
            }
        }
    }

    let scene = (
        scene_index.revision(),
        scene_index.resident_binding_revision(),
    );
    let key = CoverageKey {
        selection: selection.revision(),
        projection: projection.generation(),
        scene,
        views,
        normal_color: style.color_change_enabled,
    };
    // Eligibility is necessary, but only a successful current renderer frame
    // admits a complete boundary. Probe pending groups even while tinted.
    let candidates = if requested
        && !all_unavailable
        && projection.outline_memberships_ready(key.selection, scene)
    {
        selection
            .0
            .targets
            .iter()
            .filter(|anchor| !groups.contains(*anchor) && scene_index.resolve(anchor).is_some())
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    fallback
        .coverage
        .reconcile(key, candidates, mailbox.as_deref());
    groups.clear();
    if requested {
        groups.extend(
            selection
                .0
                .targets
                .iter()
                .filter(|anchor| !fallback.coverage.accepts(anchor))
                .cloned(),
        );
    }
    if groups != fallback.groups {
        if !groups.is_empty() {
            info!(
                groups = groups.len(),
                "Using selection coloring for groups without a complete boundary mask"
            );
        }
        fallback.groups = groups;
        fallback.revision = fallback.revision.wrapping_add(1);
    }
}

fn refresh_material_eligibility(
    state: &mut MaterialEligibility,
    materials: &mut Materials,
    projection: &SelectedRenderableProjection,
) {
    let generation = projection.generation();
    let missed_delta = state
        .generation
        .is_none_or(|observed| observed.checked_add(1) != Some(generation));
    if materials.changed() || (state.generation != Some(generation) && missed_delta) {
        state.unavailable.clear();
        state
            .unavailable
            .extend(projection.renderables().iter().filter_map(|&entity| {
                let support = materials.support(entity);
                (support != MaterialSupport::Ready).then_some((entity, support))
            }));
    } else if state.generation != Some(generation) {
        for &entity in projection.changed_renderables() {
            let support = materials.support(entity);
            if projection.renderables().contains(&entity) && support != MaterialSupport::Ready {
                state.unavailable.insert(entity, support);
            } else {
                state.unavailable.remove(&entity);
            }
        }
    }
    state.generation = Some(generation);
}
