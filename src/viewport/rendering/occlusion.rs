//! Native Bevy Hi-Z admission. An unreviewed benchmark is never an auto approval.
use crate::viewport::navigation::camera::{ArcballCamera, CameraMount};
use crate::viewport::navigation::input::ViewerInteractionGate;
use crate::viewport::navigation::interaction::InteractionState;
use crate::viewport::navigation::section_box::{
    SectionClipProjectionState, clipping::InspectionTransparency, crop::ViewportCrop,
};
use crate::viewport::presentation::{DisplayToggles, ViewerSettingsState};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SelectedTargets};
use crate::viewport::stage::StageInfo;
use bevy::camera::{
    Camera3dDepthLoadOp, MainPassResolutionOverride, Projection, visibility::RenderLayers,
};
use bevy::core_pipeline::prepass::{
    DeferredPrepass, DepthPrepass, MotionVectorPrepass, NormalPrepass,
};
use bevy::ecs::hierarchy::ChildOf;
use bevy::pbr::AtmosphereSettings;
use bevy::prelude::*;
use bevy::render::{
    ExtractSchedule, MainWorld, Render, RenderApp, RenderStartup, RenderSystems,
    batching::gpu_preprocessing::GpuPreprocessingSupport,
    occlusion_culling::OcclusionCulling,
    renderer::{RenderAdapterInfo, RenderDevice},
    view::NoIndirectDrawing,
};
use bevy::transform::TransformSystems;
use usd_bevy::route::gpu_instancing::UsdInstancedDraw;
use usd_bevy::{LiveStage, StageTime, VisualContextId};
use viewport_protocol::RenderMode;

mod compatibility;
mod receipt;
use compatibility::MeshCompatibility;

const RECIPE: &str = "bevy-0.20.1-forward-opaque-single-view-v2";
#[derive(Clone, Debug, Default, PartialEq, Eq, Resource)]
struct DeviceProof {
    fingerprint: Option<String>,
    culling: bool,
    epoch: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Baseline,
    Depth,
    Candidate,
}
impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Baseline => "baseline",
            Self::Depth => "depth",
            Self::Candidate => "candidate",
        }
    }
}
#[derive(Resource)]
struct Trial(Mode);
#[derive(Clone, Copy)]
struct ApprovedQualification {
    device: &'static str,
    recipe: &'static str,
    width: u32,
    height: u32,
    orthographic: bool,
    shadows: bool,
    camera_relative: bool,
}
// Do not populate from an environment flag or unreviewed timing data.
const APPROVED: &[ApprovedQualification] = &[];
fn auto_eligible(
    proof: &DeviceProof,
    extent: UVec2,
    orthographic: bool,
    shadows: bool,
    camera_relative: bool,
) -> bool {
    proof.culling
        && APPROVED.iter().any(|entry| {
            proof.fingerprint.as_deref() == Some(entry.device)
                && entry.recipe == RECIPE
                && entry.width == extent.x
                && entry.height == extent.y
                && entry.orthographic == orthographic
                && entry.shadows == shadows
                && entry.camera_relative == camera_relative
        })
}

/// The lighting owner writes current main-world admission in this set.
/// Occlusion must consume that same update, not the preceding frame's value.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct LightingAdmissionSet;

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
struct OwnedPrepass {
    depth: bool,
    occlusion: bool,
}

/// Run-local proof of the existing authored and presented scene revisions.
/// The canonical commit token advances synchronously, including edits that
/// have not yet reached the visual projection. This is not a new scene index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SceneRevision {
    stage_identity: (u64, u64),
    authoring: u64,
    drained: u64,
    visual_context: VisualContextId,
    index: u64,
    resident_binding: u64,
    stage_time_bits: u64,
}

impl SceneRevision {
    fn capture(live: &LiveStage, index: &SceneAnchorIndex, time: &StageTime) -> Option<Self> {
        if live.has_changes() || !time.current.is_finite() {
            return None;
        }
        Some(Self {
            stage_identity: live.stage_identity(),
            authoring: live.authoring_generation().0,
            drained: live.current_revision().0,
            visual_context: live.visual_context_id(),
            index: index.revision(),
            resident_binding: index.resident_binding_revision(),
            // Fixed USD time is part of the static-scene benchmark scope.
            stage_time_bits: if time.current == 0.0 {
                0
            } else {
                time.current.to_bits()
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Admission {
    camera: Entity,
    mode: Mode,
    extent: UVec2,
    orthographic: bool,
    shadows: bool,
    camera_relative: bool,
    stage_generation: u64,
    scene_revision: SceneRevision,
    device_epoch: u64,
    device_fingerprint: String,
}
#[derive(Resource, Clone, Default)]
struct CurrentAdmission(Option<Admission>);

pub(crate) struct QualifiedOcclusionPlugin;
impl Plugin for QualifiedOcclusionPlugin {
    fn build(&self, app: &mut App) {
        let trial = match std::env::var("NEMETON_OCCLUSION_TRIAL").as_deref() {
            Ok("baseline") => Mode::Baseline,
            Ok("depth") => Mode::Depth,
            Ok("candidate") => Mode::Candidate,
            _ => Mode::Off,
        };
        app.insert_resource(Trial(trial))
            .init_resource::<DeviceProof>()
            .init_resource::<CurrentAdmission>()
            .add_systems(
                PostUpdate,
                sync_occlusion
                    .after(LightingAdmissionSet)
                    .before(TransformSystems::Propagate),
            );
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app
                .init_resource::<DeviceProof>()
                .add_systems(RenderStartup, reset_device_proof)
                .add_systems(
                    ExtractSchedule,
                    (probe_device, receipt::extract_trial).chain(),
                )
                .add_systems(
                    Render,
                    receipt::record_prepared_frame
                        .after(RenderSystems::Render)
                        .before(RenderSystems::Cleanup),
                );
            receipt::configure(render_app.world_mut(), trial);
        }
    }
}

fn reset_device_proof(mut cached: ResMut<DeviceProof>) {
    // RenderStartup runs again on GPU recovery, even if adapter identity is unchanged.
    let epoch = cached.epoch.wrapping_add(1);
    *cached = DeviceProof { epoch, ..default() };
}

fn probe_device(
    mut main: ResMut<MainWorld>,
    mut cached: ResMut<DeviceProof>,
    support: Option<Res<GpuPreprocessingSupport>>,
    adapter: Option<Res<RenderAdapterInfo>>,
    device: Option<Res<RenderDevice>>,
) {
    let available = support.is_some() && adapter.is_some() && device.is_some();
    let changed = support.as_ref().is_some_and(|s| s.is_changed())
        || adapter.as_ref().is_some_and(|a| a.is_changed())
        || device.as_ref().is_some_and(|d| d.is_changed());
    if !available {
        if cached.fingerprint.is_some() || cached.culling {
            cached.fingerprint = None;
            cached.culling = false;
        }
    } else if cached.fingerprint.is_none() || changed {
        let next = DeviceProof {
            epoch: cached.epoch,
            culling: support.as_ref().is_some_and(|s| s.is_culling_supported()),
            fingerprint: adapter.zip(device).map(|(adapter, device)| {
                format!(
                    "{:?};features={:?};limits={:?}",
                    &**adapter,
                    device.features(),
                    device.limits()
                )
            }),
        };
        if *cached != next {
            *cached = next;
        }
    }
    if let Some(mut proof) = main.get_resource_mut::<DeviceProof>() {
        if *proof != *cached {
            info!("Occlusion device proof: {:?}", *cached);
            *proof = (*cached).clone();
        }
    }
}

fn clipping_clear(settings: &ViewerSettingsState, clipping: &SectionClipProjectionState) -> bool {
    !settings.section_box_enabled() && clipping.occlusion_compatible()
}

fn free_camera(mount: &CameraMount, arcball: bool) -> bool {
    arcball && matches!(mount, CameraMount::Arcball)
}

/// Baseline cannot claim to be the original pipeline if another owner
/// already installed a depth prepass. Never remove components we don't own.
fn owned_markers(
    desired: Option<Mode>,
    depth: bool,
    occlusion: bool,
    owned: Option<OwnedPrepass>,
) -> (bool, bool, Option<OwnedPrepass>) {
    let want_depth = matches!(desired, Some(Mode::Depth | Mode::Candidate));
    let want_occlusion = desired == Some(Mode::Candidate);
    let own_depth = owned.is_some_and(|owned| owned.depth);
    let own_occlusion = owned.is_some_and(|owned| owned.occlusion);
    let actual_depth = want_depth || (depth && !own_depth);
    let actual_occlusion = want_occlusion || (occlusion && !own_occlusion);
    let next = OwnedPrepass {
        depth: want_depth && (own_depth || !depth),
        occlusion: want_occlusion && (own_occlusion || !occlusion),
    };
    (
        actual_depth,
        actual_occlusion,
        (next.depth || next.occlusion).then_some(next),
    )
}

#[derive(bevy::ecs::system::SystemParam)]
struct SceneAdmission<'w> {
    crop: Option<Res<'w, ViewportCrop>>,
    inspection: Option<Res<'w, InspectionTransparency>>,
    stage: Option<Res<'w, StageInfo>>,
    selected: Option<Res<'w, SelectedTargets>>,
    clipping: Res<'w, SectionClipProjectionState>,
    interaction: Option<Res<'w, InteractionState>>,
    mount: Res<'w, CameraMount>,
    live: Option<NonSend<'w, LiveStage>>,
    index: Option<Res<'w, SceneAnchorIndex>>,
    time: Option<Res<'w, StageTime>>,
}

impl SceneAdmission<'_> {
    fn scene_revision(&self) -> Option<SceneRevision> {
        SceneRevision::capture(
            self.live.as_deref()?,
            self.index.as_deref()?,
            self.time.as_deref()?,
        )
    }
}

fn sync_occlusion(
    mut commands: Commands,
    proof: Res<DeviceProof>,
    trial: Res<Trial>,
    settings: Res<ViewerSettingsState>,
    toggles: Res<DisplayToggles>,
    gate: ViewerInteractionGate,
    scene: SceneAdmission,
    cameras: Query<(
        Entity,
        &Camera,
        &Camera3d,
        Option<&Projection>,
        Option<&Msaa>,
        Has<ArcballCamera>,
        Has<NoIndirectDrawing>,
        Has<DeferredPrepass>,
        Has<NormalPrepass>,
        Has<MotionVectorPrepass>,
        Has<DepthPrepass>,
        Has<OcclusionCulling>,
        Has<MainPassResolutionOverride>,
        Option<&OwnedPrepass>,
        (Has<ChildOf>, Has<AtmosphereSettings>, Option<&RenderLayers>),
    )>,
    meshes: MeshCompatibility,
    packed: Query<(), With<UsdInstancedDraw>>,
    mut admission: ResMut<CurrentAdmission>,
    mut previous_generation: Local<Option<u64>>,
) {
    let generation = scene
        .stage
        .as_ref()
        .map(|stage| stage.activation_generation);
    let switched = previous_generation.is_some() && *previous_generation != generation;
    *previous_generation = generation;
    let mut active = cameras.iter().filter(|(_, camera, ..)| camera.is_active);
    let chosen = active.next().filter(|_| active.next().is_none());
    let mut admitted = None;
    // Cheap production gate precedes all mesh scans.
    if (trial.0 != Mode::Off || !APPROVED.is_empty())
        && proof.culling
        && proof.fingerprint.is_some()
        && !cfg!(feature = "solari")
        && !switched
        && !gate.locked()
        && !gate.transition()
        && toggles.renderer.render_mode == RenderMode::Shaded
        && !toggles.renderer.edges
        && !toggles.renderer.grid
        && !toggles.show_world_axes
        && !toggles.show_prim_markers
        && !toggles.show_skeleton
        && !toggles.show_physics
        && !toggles.show_colliders
        && clipping_clear(&settings, &scene.clipping)
        && !settings.0.sampling.preference.enabled
        && scene.crop.as_ref().is_none_or(|crop| !crop.enabled())
        && scene.inspection.as_ref().is_none_or(|inspection| {
            scene.stage.as_ref().is_some_and(|stage| {
                inspection
                    .opacity(stage.activation_generation, RenderMode::Shaded)
                    .is_none()
            })
        })
        && scene
            .selected
            .as_ref()
            .is_none_or(|selected| selected.0.targets.is_empty())
        && scene
            .interaction
            .as_ref()
            .is_none_or(|interaction| !interaction.owns_pointer())
        && packed.is_empty()
        && std::env::var_os("NEMETON_QUALIFY_SECTION_CAPS").is_none()
        && std::env::var_os("NEMETON_QUALIFY_RECTANGLE_VISIBILITY").is_none()
    {
        if let Some((
            entity,
            camera,
            camera3d,
            projection,
            msaa,
            arcball,
            direct,
            deferred,
            normals,
            motion,
            depth,
            occlusion,
            resolution_override,
            owned,
            (parent, atmosphere, layers),
        )) = chosen
        {
            if free_camera(&scene.mount, arcball)
                && !parent
                && !atmosphere
                && !direct
                && !deferred
                && !normals
                && !motion
                && !resolution_override
                && matches!(msaa, Some(Msaa::Off))
                && layers.is_none_or(|layers| *layers == RenderLayers::default())
                && matches!(camera3d.depth_load_op, Camera3dDepthLoadOp::Clear(value) if value == 0.0)
                && (!occlusion || owned.is_some_and(|owned| owned.occlusion))
                && matches!(
                    projection,
                    Some(Projection::Perspective(_) | Projection::Orthographic(_))
                )
            {
                if let (Some(extent), Some(stage_generation), Some(scene_revision)) = (
                    camera.physical_viewport_size(),
                    generation,
                    scene.scene_revision(),
                ) {
                    let orthographic = matches!(projection, Some(Projection::Orthographic(_)));
                    let camera_relative = settings.0.camera_relative_lighting_admitted;
                    let mode = if trial.0 == Mode::Off {
                        if auto_eligible(
                            &proof,
                            extent,
                            orthographic,
                            toggles.renderer.shadows,
                            camera_relative,
                        ) {
                            Mode::Candidate
                        } else {
                            Mode::Off
                        }
                    } else {
                        trial.0
                    };
                    if extent.min_element() > 0
                        && mode != Mode::Off
                        && (mode != Mode::Baseline
                            || !depth
                            || owned.is_some_and(|owned| owned.depth))
                        && meshes.qualified()
                    {
                        admitted = Some(Admission {
                            camera: entity,
                            mode,
                            extent,
                            orthographic,
                            shadows: toggles.renderer.shadows,
                            camera_relative,
                            stage_generation,
                            scene_revision,
                            device_epoch: proof.epoch,
                            device_fingerprint: proof.fingerprint.clone().unwrap_or_default(),
                        });
                    }
                }
            }
        }
    }
    for (entity, _, _, _, _, _, _, _, _, _, depth, occlusion, _, owned, _) in &cameras {
        let desired = admitted
            .as_ref()
            .filter(|entry| entry.camera == entity)
            .map(|entry| entry.mode);
        let (want_depth, want_occlusion, next) =
            owned_markers(desired, depth, occlusion, owned.copied());
        let mut entity_commands = commands.entity(entity);
        if depth && !want_depth {
            entity_commands.remove::<DepthPrepass>();
        }
        if occlusion && !want_occlusion {
            entity_commands.remove::<OcclusionCulling>();
        }
        if want_depth && !depth {
            entity_commands.insert(DepthPrepass);
        }
        if want_occlusion && !occlusion {
            entity_commands.insert(OcclusionCulling);
        }
        if next != owned.copied() {
            if let Some(next) = next {
                entity_commands.insert(next);
            } else {
                entity_commands.remove::<OwnedPrepass>();
            }
        }
    }
    if admission.0 != admitted {
        info!(
            "Occlusion qualification trial: {:?}; recipe={RECIPE}",
            admitted
        );
        admission.0 = admitted;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/occlusion_tests.rs"]
mod tests;
