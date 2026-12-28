//! Immutable, transition-bound workspace transfer. No document bytes or
//! authoring operations are copied; the new owner activates the canonical target.
use super::{Mode, Request, read, target_transition, write};
use crate::api::{ViewerSettingsState, ViewportCommandInbox};
use crate::viewport::navigation::camera::{
    ArcballCamera, CameraMount, FlyTo, sync_pan_orbit_from_arcball,
};
use crate::viewport::rendering::scene::visualization::DisplayToggles;
use crate::viewport::stage::StageInfo;
use bevy::camera_controller::pan_orbit_camera::controller::component::PanOrbitCamera;
use bevy::{camera::Projection, prelude::*};
use project_protocol::ProjectActivationCommand;
use serde::{Deserialize, Serialize};
use std::io;
use viewport_protocol::{
    CameraSource, GroundGridOrigin, OverlayKind, RendererConfiguration, SamplingPreference,
    SelectionPresentationSettings, ViewerEnvironmentSettings, ViewportCommand,
    ViewportCommandEnvelope,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CameraPose {
    focus: [f32; 3],
    translation: [f32; 3],
    rotation: [f32; 4],
    yaw: f32,
    elevation: f32,
    distance: f32,
    projection: ProjectionPose,
    source: CameraSource,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProjectionPose {
    Perspective { fov: f32 },
    Orthographic { scale: f32 },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settings {
    renderer: RendererConfiguration,
    environment: ViewerEnvironmentSettings,
    sampling: SamplingPreference,
    selection: SelectionPresentationSettings,
    section_box: bool,
    grid_origin: GroundGridOrigin,
    axes: bool,
    markers: bool,
    skeleton: bool,
    physics: bool,
    colliders: bool,
    marker_bias: f32,
    light_scale: f32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspaceTransfer {
    version: u16,
    request: Request,
    activation: Option<ProjectActivationCommand>,
    camera: Option<CameraPose>,
    settings: Option<Settings>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RestoredReceipt {
    transition_id: String,
    launch_id: String,
    owner_pid: u32,
    mode: Mode,
    generation: u64,
}
#[derive(Resource, Default)]
struct RestoreProgress {
    issued: bool,
    applied_camera: bool,
    finished: bool,
}
fn blocked(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

impl CameraPose {
    fn capture(world: &mut World) -> io::Result<Self> {
        let source = match world
            .get_resource::<CameraMount>()
            .ok_or_else(|| blocked("Missing camera authority"))?
        {
            CameraMount::Arcball => CameraSource::Arcball,
            CameraMount::Mounted { prim_path } => CameraSource::Authored {
                prim_path: prim_path.clone(),
            },
        };
        let mut query = world.query_filtered::<(&ArcballCamera, &Transform, &Projection), Without<usd_bevy::UsdCamera>>();
        let (camera, transform, projection) = query
            .single(world)
            .map_err(|_| blocked("No unique active viewport camera"))?;
        let projection = match projection {
            Projection::Perspective(value) => ProjectionPose::Perspective { fov: value.fov },
            Projection::Orthographic(value) => ProjectionPose::Orthographic { scale: value.scale },
            _ => return Err(blocked("Unsupported viewport camera projection")),
        };
        let pose = Self {
            focus: camera.focus.to_array(),
            translation: transform.translation.to_array(),
            rotation: transform.rotation.to_array(),
            yaw: camera.yaw,
            elevation: camera.elevation,
            distance: camera.distance,
            projection,
            source,
        };
        pose.validate()?;
        Ok(pose)
    }
    fn validate(&self) -> io::Result<()> {
        let rotation = Quat::from_array(self.rotation);
        let projection_valid = match self.projection {
            ProjectionPose::Perspective { fov } => {
                fov.is_finite() && fov > 0.0 && fov < std::f32::consts::PI
            }
            ProjectionPose::Orthographic { scale } => scale.is_finite() && scale > 0.0,
        };
        if !projection_valid
            || !Vec3::from_array(self.focus).is_finite()
            || !Vec3::from_array(self.translation).is_finite()
            || !rotation.is_finite()
            || (rotation.length_squared() - 1.0).abs() > 0.01
            || !self.yaw.is_finite()
            || !self.elevation.is_finite()
            || !self.distance.is_finite()
            || self.distance <= 0.0
        {
            return Err(blocked("Invalid authoritative camera pose"));
        }
        Ok(())
    }
    fn matches(&self, world: &mut World) -> io::Result<bool> {
        let actual = Self::capture(world)?;
        let near = |a: f32, b: f32| (a - b).abs() <= 1.0e-5 * a.abs().max(b.abs()).max(1.0);
        let vector_near = |a: [f32; 3], b: [f32; 3]| a.into_iter().zip(b).all(|(a, b)| near(a, b));
        let rotation_near = Quat::from_array(actual.rotation)
            .dot(Quat::from_array(self.rotation))
            .abs()
            >= 1.0 - 1.0e-6;
        let projection_near = match (&self.projection, &actual.projection) {
            (ProjectionPose::Perspective { fov: a }, ProjectionPose::Perspective { fov: b }) => {
                near(*a, *b)
            }
            (
                ProjectionPose::Orthographic { scale: a },
                ProjectionPose::Orthographic { scale: b },
            ) => near(*a, *b),
            _ => false,
        };
        Ok(actual.source == self.source
            && vector_near(actual.focus, self.focus)
            && vector_near(actual.translation, self.translation)
            && rotation_near
            && near(actual.yaw, self.yaw)
            && near(actual.elevation, self.elevation)
            && near(actual.distance, self.distance)
            && projection_near)
    }
    fn apply(&self, world: &mut World) -> io::Result<()> {
        self.validate()?;
        if let Some(mut fly) = world.get_resource_mut::<FlyTo>() {
            fly.cancel();
        }
        let mut query = world.query_filtered::<(
            &mut ArcballCamera,
            &mut Transform,
            &mut Projection,
            Option<&mut PanOrbitCamera>,
        ), Without<usd_bevy::UsdCamera>>();
        let (mut camera, mut transform, mut projection, pan_orbit) = query
            .single_mut(world)
            .map_err(|_| blocked("Target camera unavailable"))?;
        camera.set_focus_dvec3(Vec3::from_array(self.focus).as_dvec3());
        camera.yaw = self.yaw;
        camera.elevation = self.elevation;
        camera.distance = self.distance;
        camera.zoom_target = f64::from(self.distance);
        transform.translation = Vec3::from_array(self.translation);
        transform.rotation = Quat::from_array(self.rotation);
        match self.projection {
            ProjectionPose::Perspective { fov } => {
                if let Projection::Perspective(value) = &mut *projection {
                    value.fov = fov;
                } else {
                    *projection = Projection::Perspective(bevy::camera::PerspectiveProjection {
                        fov,
                        ..Default::default()
                    });
                }
            }
            ProjectionPose::Orthographic { scale } => {
                if let Projection::Orthographic(value) = &mut *projection {
                    value.scale = scale;
                } else {
                    *projection = Projection::Orthographic(bevy::camera::OrthographicProjection {
                        scale,
                        ..bevy::camera::OrthographicProjection::default_3d()
                    });
                }
            }
        }
        if let Some(mut pan_orbit) = pan_orbit {
            sync_pan_orbit_from_arcball(&camera, &mut pan_orbit);
        }
        Ok(())
    }
}
impl Settings {
    fn capture(world: &World) -> io::Result<Self> {
        let toggles = world
            .get_resource::<DisplayToggles>()
            .ok_or_else(|| blocked("Missing presentation authority"))?;
        let viewer = world
            .get_resource::<ViewerSettingsState>()
            .ok_or_else(|| blocked("Missing viewer settings authority"))?
            .read_model();
        Ok(Self {
            renderer: toggles.renderer,
            environment: viewer.environment,
            sampling: viewer.sampling.preference,
            selection: viewer.selection,
            section_box: viewer.section_box.enabled,
            grid_origin: toggles.ground_grid_origin,
            axes: toggles.show_world_axes,
            markers: toggles.show_prim_markers,
            skeleton: toggles.show_skeleton,
            physics: toggles.show_physics,
            colliders: toggles.show_colliders,
            marker_bias: toggles.prim_marker_bias,
            light_scale: toggles.light_intensity_scale,
        })
    }
    fn commands(&self, source: CameraSource) -> Vec<ViewportCommand> {
        let mut commands = vec![
            ViewportCommand::SetRendererConfiguration {
                configuration: self.renderer,
            },
            ViewportCommand::SetEnvironmentSettings {
                settings: self.environment.clone(),
            },
            ViewportCommand::SetSamplingPreference {
                preference: self.sampling,
            },
            ViewportCommand::SetSelectionPresentationSettings {
                settings: self.selection.clone(),
            },
            ViewportCommand::SetSectionBox {
                enabled: self.section_box,
            },
            ViewportCommand::SetGroundGridOrigin {
                origin: self.grid_origin,
            },
            ViewportCommand::SetPrimMarkerBias {
                bias: self.marker_bias,
            },
            ViewportCommand::SetLightIntensity {
                scale: self.light_scale,
            },
            ViewportCommand::SetCameraSource { source },
        ];
        for (overlay, enabled) in [
            (OverlayKind::WorldAxes, self.axes),
            (OverlayKind::PrimMarkers, self.markers),
            (OverlayKind::Skeleton, self.skeleton),
            (OverlayKind::Physics, self.physics),
            (OverlayKind::Colliders, self.colliders),
        ] {
            commands.push(ViewportCommand::SetOverlay { overlay, enabled });
        }
        commands
    }
    fn matches(&self, world: &World) -> bool {
        Self::capture(world).ok().is_some_and(|actual| {
            actual.renderer == self.renderer
                && actual.environment == self.environment
                && actual.sampling == self.sampling
                && actual.selection == self.selection
                && actual.section_box == self.section_box
                && actual.grid_origin == self.grid_origin
                && actual.axes == self.axes
                && actual.markers == self.markers
                && actual.skeleton == self.skeleton
                && actual.physics == self.physics
                && actual.colliders == self.colliders
                && actual.marker_bias == self.marker_bias
                && actual.light_scale == self.light_scale
        })
    }
}
/// Capture only after the owner has reconciled admitted work. The descriptor
/// contains a canonical activation identity, not a local Stage pointer or path.
pub(crate) fn capture(world: &mut World, request: &Request) -> io::Result<()> {
    if !super::workspace_quiescent(world) {
        return Err(blocked("Workspace operations are not settled"));
    }
    let (activation, camera, settings) = if world.get_non_send::<usd_bevy::LiveStage>().is_some() {
        let active = crate::document::stage_project::activation::active_project_stage(world)
            .ok_or_else(|| blocked("Active document has no canonical Project identity"))?;
        let info = world
            .get_resource::<StageInfo>()
            .ok_or_else(|| blocked("Missing active stage information"))?;
        if info.activation_generation != active.generation
            || !matches!(
                info.initial_gpu_projection.as_ref(),
                Some(viewport_protocol::InitialGpuProjection::Complete)
            )
        {
            return Err(blocked("Active Project projection has not settled"));
        }
        let activation = ProjectActivationCommand::new(
            format!("restore-{}", request.id),
            1,
            active.project_id,
            active.target,
        );
        (
            Some(activation),
            Some(CameraPose::capture(world)?),
            Some(Settings::capture(world)?),
        )
    } else {
        (None, None, None)
    };
    let transfer = WorkspaceTransfer {
        version: 1,
        request: request.clone(),
        activation,
        camera,
        settings,
    };
    // Capture is repeated only before irreversible owner release. The latest
    // revision-qualified document decision has already been resolved.
    super::replace("workspace.json", &transfer)
}
pub(crate) fn validate_source_capture(request: &Request) -> io::Result<()> {
    let transfer: WorkspaceTransfer =
        read("workspace.json")?.ok_or_else(|| blocked("Missing prepared source descriptor"))?;
    if transfer.version != 1 || &transfer.request != request {
        return Err(blocked("Prepared descriptor belongs to another transition"));
    }
    match (&transfer.activation, &transfer.camera, &transfer.settings) {
        (Some(activation), Some(camera), Some(_)) => {
            activation.validate().map_err(io::Error::other)?;
            camera.validate()?;
        }
        (None, None, None) => {}
        _ => return Err(blocked("Incomplete prepared descriptor")),
    }
    Ok(())
}
fn target_transfer() -> io::Result<Option<WorkspaceTransfer>> {
    let Some(id) = target_transition()? else {
        return Ok(None);
    };
    let transfer: WorkspaceTransfer = read("workspace.json")?
        .ok_or_else(|| blocked("Missing workspace restoration descriptor"))?;
    if transfer.version != 1
        || transfer.request.id != id
        || transfer.request.source == transfer.request.target
    {
        return Err(blocked("Mismatched workspace restoration descriptor"));
    }
    if let Some(activation) = &transfer.activation {
        activation.validate().map_err(io::Error::other)?;
    }
    Ok(Some(transfer))
}
pub fn target_activation() -> io::Result<Option<ProjectActivationCommand>> {
    Ok(target_transfer()?.and_then(|transfer| transfer.activation))
}
/// Target owner restores settings through the ordinary command bridge. The
/// camera pose is applied on the owning thread after canonical GPU projection.
pub(crate) fn advance_restoration(world: &mut World, mode: Mode) -> io::Result<()> {
    if world
        .get_resource::<RestoreProgress>()
        .is_some_and(|progress| progress.finished)
    {
        return Ok(());
    }
    let Some(transfer) = target_transfer()? else {
        world.insert_resource(RestoreProgress {
            finished: true,
            ..Default::default()
        });
        return Ok(());
    };
    if transfer.request.target != mode {
        return Err(blocked("Restoration target mode mismatch"));
    }
    let Some(expected) = transfer.activation else {
        return Ok(());
    };
    if restoration_ready(mode)? {
        return Ok(());
    }
    let Some(active) = crate::document::stage_project::activation::active_project_stage(world)
    else {
        return Ok(());
    };
    if active.project_id != expected.project_id
        || active.target != expected.target
        || active.generation != expected.generation
    {
        return Err(blocked("Target activated a different Project or scene"));
    }
    if !world.get_resource::<StageInfo>().is_some_and(|info| {
        info.activation_generation == expected.generation
            && matches!(
                info.initial_gpu_projection.as_ref(),
                Some(viewport_protocol::InitialGpuProjection::Complete)
            )
    }) {
        return Ok(());
    }
    let settings = transfer
        .settings
        .ok_or_else(|| blocked("Missing transferred settings"))?;
    let camera = transfer
        .camera
        .ok_or_else(|| blocked("Missing transferred camera"))?;
    if !world.contains_resource::<RestoreProgress>() {
        world.insert_resource(RestoreProgress::default());
    }
    if !world.resource::<RestoreProgress>().issued {
        let commands = settings.commands(camera.source.clone());
        let mut inbox = world
            .get_resource_mut::<ViewportCommandInbox>()
            .ok_or_else(|| blocked("Target command bridge unavailable"))?;
        for (index, command) in commands.into_iter().enumerate() {
            inbox
                .push_trusted_local(ViewportCommandEnvelope::new(
                    format!("restore-{}-{index}", transfer.request.id),
                    command,
                ))
                .map_err(|_| blocked("Restoration command has unexpected transport identity"))?;
        }
        drop(inbox);
        world.resource_mut::<RestoreProgress>().issued = true;
        return Ok(());
    }
    if !settings.matches(world) {
        return Ok(());
    }
    let mount_matches =
        world
            .get_resource::<CameraMount>()
            .is_some_and(|mount| match (mount, &camera.source) {
                (CameraMount::Arcball, CameraSource::Arcball) => true,
                (
                    CameraMount::Mounted { prim_path },
                    CameraSource::Authored {
                        prim_path: expected,
                    },
                ) => prim_path == expected,
                _ => false,
            });
    if !mount_matches {
        return Ok(());
    }
    if !world.resource::<RestoreProgress>().applied_camera {
        camera.apply(world)?;
        world.resource_mut::<RestoreProgress>().applied_camera = true;
        return Ok(());
    }
    // Prove the actual settled camera after at least one subsequent owner update.
    // Never attest a pose that a framing, animation or navigation system replaced.
    if !camera.matches(world)? {
        camera.apply(world)?;
        return Ok(());
    }
    // The frontend must also accept the activation and its authoritative snapshot.
    write(
        "restored.json",
        &RestoredReceipt {
            transition_id: transfer.request.id,
            launch_id: super::launch_id()?,
            owner_pid: std::process::id(),
            mode,
            generation: expected.generation,
        },
    )?;
    world.resource_mut::<RestoreProgress>().finished = true;
    Ok(())
}
pub(crate) fn restoration_ready(mode: Mode) -> io::Result<bool> {
    let Some(transfer) = target_transfer()? else {
        return Ok(true);
    };
    if transfer.request.target != mode {
        return Err(blocked("Restoration target mismatch"));
    }
    let Some(activation) = transfer.activation else {
        return Ok(true);
    };
    let Some(receipt): Option<RestoredReceipt> = read("restored.json")? else {
        return Ok(false);
    };
    let renderer: super::RendererReceipt =
        read("ready.json")?.ok_or_else(|| blocked("Target renderer readiness absent"))?;
    Ok(receipt.transition_id == transfer.request.id
        && receipt.launch_id == super::launch_id()?
        && receipt.mode == mode
        && receipt.owner_pid == renderer.owner_pid
        && receipt.generation == activation.generation)
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/app/mode_workspace_tests.rs"]
mod tests;
